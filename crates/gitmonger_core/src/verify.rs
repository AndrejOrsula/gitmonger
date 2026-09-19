//! Read-only verification of a split history produced by another tool.
//!
//! Verification works from the first-parent commit chain and from the net
//! base..against tree diff. It accepts dirty and detached repositories and
//! never writes Git state.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::ops::Range;
use std::path::Path;

use serde::Serialize;
use thiserror::Error;

use crate::check::{Finding, Severity, Summary};
use crate::model::{self, Plan, PlanFormat};
use crate::signature::{SignatureDisposition, classify_signature};
use gitmonger_vcs::{
    BackendError, ChangedEntry, HunkEdit, Storage, TextEdit, TreeEntry, VcsBackend, Writer,
};

/// Options controlling foreign-history verification.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VerifyOptions {
    /// Require every commit to have Git status G.
    pub require_good_signature: bool,
    /// Execute the authored gate in the repository work-tree after auditing.
    pub gate: Option<crate::GateOptions>,
}

/// One commit audited by verify.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedCommit {
    /// Resolved commit object id.
    pub oid: String,
    /// Git signature status.
    pub signature: char,
}

/// The complete read-only verification result.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VerifyReport {
    /// Gate execution and restoration evidence, when requested and run.
    pub gate: Option<crate::gate::session::GateReport>,
    /// Coverage, tree, signature, and provenance findings.
    pub findings: Vec<Finding>,
    /// Counts for the audited commit series and net source paths.
    pub summary: Summary,
    /// Resolved range base object id.
    pub base: String,
    /// Resolved range head object id.
    pub head: String,
    /// Resolved object id named by against.
    pub against: String,
    /// The range head tree object id.
    pub tree: String,
    /// Audited commits in chronological order.
    pub commits: Vec<VerifiedCommit>,
    /// Whether verification has no error findings.
    pub matches: bool,
}

impl VerifyReport {
    /// Return the public verification exit code.
    ///
    /// Repository errors take precedence over tree or signature errors, which
    /// in turn take precedence over coverage errors. Warnings are successful.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        let gate_exit = self
            .gate
            .as_ref()
            .map(crate::gate::session::GateReport::exit_code);
        if gate_exit == Some(5)
            || has_error_code(&self.findings, "repo.")
            || has_error_code(&self.findings, "gate.base_failed")
            || has_error_code(&self.findings, "gate.target_failed")
        {
            5
        } else if has_error_code(&self.findings, "verify.") {
            4
        } else if gate_exit == Some(3) || has_error_code(&self.findings, "gate.") {
            3
        } else if self
            .findings
            .iter()
            .any(|finding| finding.severity == Severity::Error)
        {
            2
        } else {
            0
        }
    }
}

/// Errors that prevent the verification audit from being run.
#[derive(Debug, Error)]
pub enum VerifyError {
    /// The repository backend could not read the requested object or state.
    #[error("{0}")]
    Backend(#[source] BackendError),
    /// The range is not an exact, non-empty base..head expression.
    #[error("invalid verification range {range}: {message}")]
    InvalidRange {
        /// Original range expression.
        range: String,
        /// Validation detail.
        message: String,
    },
    /// The head does not reach the requested base through a linear chain.
    #[error("verification range {range} is not linear: {message}")]
    NonLinearRange {
        /// Original range expression.
        range: String,
        /// Traversal detail.
        message: String,
    },
    /// A tree object returned structurally invalid entries.
    #[error("invalid repository tree {tree}: {message}")]
    InvalidTree {
        /// Tree object id.
        tree: String,
        /// Structural or allocation detail.
        message: String,
    },
    /// The read-only diff could not represent or allocate its state.
    #[error("verification resources unavailable: {message}")]
    Resources {
        /// Resource failure detail.
        message: String,
    },
    /// The explicit gate argv is not directly executable.
    #[error("invalid gate argv: {message}")]
    Usage {
        /// Validation detail.
        message: String,
    },
}

impl VerifyError {
    /// Stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Backend(error) => error.code(),
            Self::InvalidRange { .. } => "repo.invalid_range",
            Self::NonLinearRange { .. } => "repo.non_linear_range",
            Self::InvalidTree { .. } => "repo.tree",
            Self::Resources { .. } => "repo.resources",
            Self::Usage { .. } => "usage",
        }
    }

    /// Human-readable error message.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Backend(error) => error.message(),
            Self::InvalidRange { message, .. }
            | Self::NonLinearRange { message, .. }
            | Self::InvalidTree { message, .. }
            | Self::Resources { message }
            | Self::Usage { message } => message,
        }
    }

    /// Public exit code for an operation that could not produce a report.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Usage { .. } => 1,
            Self::Backend(error) if error.code().starts_with("repo.") => 5,
            Self::InvalidRange { .. }
            | Self::NonLinearRange { .. }
            | Self::InvalidTree { .. }
            | Self::Resources { .. } => 5,
            Self::Backend(_) => 4,
        }
    }
}

/// Verify range against the independent target commit against.
///
/// The backend uses an in-memory writer storage mode unless an explicit gate is
/// requested. Gated verification uses persistent storage only for temporary
/// checkout and restores the original working-copy state before returning.
///
/// # Errors
///
/// Returns [`VerifyError`] when the repository cannot be opened or the range
/// cannot be resolved as a linear first-parent history.
pub fn verify(
    path: &Path,
    range: &str,
    against: &str,
    options: &VerifyOptions,
) -> Result<VerifyReport, VerifyError> {
    if let Some(gate) = options.gate.as_ref() {
        crate::gate::process::validate_argv(&gate.argv).map_err(|error| VerifyError::Usage {
            message: error.to_string(),
        })?;
    }
    let storage = if options.gate.is_some() {
        Storage::Persistent
    } else {
        Storage::Memory
    };
    let mut backend = Writer::open(path, storage).map_err(VerifyError::Backend)?;
    let mut audit_options = options.clone();
    audit_options.gate = None;
    let mut report = verify_with_backend(&backend, range, against, &audit_options)?;
    if let Some(gate) = options.gate.as_ref()
        && report.exit_code() == 0
    {
        run_gate(&mut backend, &mut report, gate)?;
    }
    Ok(report)
}

/// Verify using an already opened read-only backend.
///
/// # Errors
///
/// Returns [`VerifyError`] when a requested object cannot be read or the range
/// is empty, non-ancestral, or contains a merge commit.
pub fn verify_with_backend<B: VcsBackend>(
    backend: &B,
    range: &str,
    against: &str,
    options: &VerifyOptions,
) -> Result<VerifyReport, VerifyError> {
    if options.gate.is_some() {
        return Err(VerifyError::Usage {
            message: "gated verification requires the repository-backed verify entry point"
                .to_owned(),
        });
    }
    let inputs = load_inputs(backend, range, against)?;
    let source_changes = source_changes(inputs.snapshot.changes);
    let source_paths = source_changes.keys().cloned().collect::<BTreeSet<_>>();
    let mut findings = Vec::new();
    let audited = audit_records(
        backend,
        &inputs.records,
        &source_paths,
        options.require_good_signature,
        &mut findings,
    )?;
    let output_changes = audited.output_changes;
    let per_commit_changes = audited.per_commit_changes;
    append_unknown_output_findings(&mut findings, &source_paths, &per_commit_changes);
    audit_coverage(backend, &source_changes, &output_changes, &mut findings)?;

    if inputs.head.tree != inputs.against.tree {
        findings.push(finding(
            "verify.tree_mismatch",
            Severity::Error,
            None,
            None,
            format!(
                "range head tree {} does not match against tree {}",
                inputs.head.tree, inputs.against.tree
            ),
        ));
    }

    audit_provenance(
        backend,
        &inputs.against,
        &inputs.base,
        &inputs.records,
        &per_commit_changes,
        &mut findings,
    )?;

    findings.sort_by(|left, right| {
        (
            left.code.as_str(),
            left.path.as_deref().unwrap_or_default(),
            left.unit.unwrap_or(usize::MAX),
            left.message.as_str(),
        )
            .cmp(&(
                right.code.as_str(),
                right.path.as_deref().unwrap_or_default(),
                right.unit.unwrap_or(usize::MAX),
                right.message.as_str(),
            ))
    });
    let assigned = source_paths
        .iter()
        .filter(|path| {
            output_changes
                .get(*path)
                .is_some_and(|changes| !changes.is_empty())
        })
        .count();
    let mut report = VerifyReport {
        gate: None,
        findings,
        summary: Summary {
            units: inputs.records.len(),
            paths: source_paths.len(),
            assigned,
        },
        base: inputs.base.oid,
        head: inputs.head.oid,
        against: inputs.against.oid,
        tree: inputs.head.tree,
        commits: audited.verified_commits,
        matches: false,
    };
    report.matches = report.exit_code() == 0;
    Ok(report)
}

fn run_gate<B: VcsBackend>(
    backend: &mut B,
    report: &mut VerifyReport,
    options: &crate::GateOptions,
) -> Result<(), VerifyError> {
    // The caller owns this lock for the complete checkout, execution, and
    // restoration sequence.  The session coordinator assumes it is held.
    let _lock = backend.acquire_gate_lock().map_err(VerifyError::Backend)?;
    let state = backend.state().map_err(VerifyError::Backend)?;
    if state.dirty {
        return Err(VerifyError::Backend(BackendError::new(
            "repo.dirty",
            "gated verification requires a clean working copy",
        )));
    }
    let commits = gate_commits(backend, report)?;
    let gate_report = crate::gate::session::execute(backend, &commits, options, None);
    report.findings.extend(gate_report.findings.iter().cloned());
    report.gate = Some(gate_report);
    report.matches = report.exit_code() == 0;
    Ok(())
}

fn gate_commits<B: VcsBackend>(
    backend: &B,
    report: &VerifyReport,
) -> Result<Vec<crate::gate::session::GateCommit>, VerifyError> {
    let base = backend
        .read_commit(&report.base)
        .map_err(VerifyError::Backend)?;
    let target = backend
        .read_commit(&report.against)
        .map_err(VerifyError::Backend)?;
    let capacity = report
        .commits
        .len()
        .checked_add(2)
        .ok_or_else(|| allocation_error("gate commit count overflow"))?;
    let mut commits = Vec::new();
    commits
        .try_reserve_exact(capacity)
        .map_err(|error| allocation_error(&format!("gate commit sequence: {error}")))?;
    commits.push(crate::gate::session::GateCommit {
        stage: crate::GateStage::Base,
        oid: base.oid,
        tree: base.tree,
        paths: Vec::new(),
    });
    commits.push(crate::gate::session::GateCommit {
        stage: crate::GateStage::Target,
        oid: target.oid,
        tree: target.tree,
        paths: Vec::new(),
    });
    for (index, verified) in report.commits.iter().enumerate() {
        let unit = index
            .checked_add(1)
            .ok_or_else(|| allocation_error("gate unit index overflow"))?;
        let record = backend
            .read_commit(&verified.oid)
            .map_err(VerifyError::Backend)?;
        let changes = commit_changes(backend, &record)?;
        commits.push(crate::gate::session::GateCommit {
            stage: crate::GateStage::Unit { unit },
            oid: record.oid,
            tree: record.tree,
            paths: gate_paths(&changes),
        });
    }
    Ok(commits)
}

fn gate_paths(changes: &[ChangedEntry]) -> Vec<String> {
    changes
        .iter()
        .filter_map(|change| {
            change
                .after
                .as_ref()
                .filter(|entry| is_regular_mode(entry.mode))
                .map(|_| change.path.clone())
        })
        .collect()
}

struct VerifyInputs {
    base: gitmonger_vcs::CommitRecord,
    head: gitmonger_vcs::CommitRecord,
    against: gitmonger_vcs::CommitRecord,
    records: Vec<gitmonger_vcs::CommitRecord>,
    snapshot: gitmonger_vcs::Snapshot,
}

fn load_inputs<B: VcsBackend>(
    backend: &B,
    range: &str,
    against: &str,
) -> Result<VerifyInputs, VerifyError> {
    let (base_ref, head_ref) = parse_range(range)?;
    let base = backend
        .read_commit(base_ref)
        .map_err(VerifyError::Backend)?;
    let head = backend
        .read_commit(head_ref)
        .map_err(VerifyError::Backend)?;
    if base.oid == head.oid {
        return Err(VerifyError::InvalidRange {
            range: range.to_owned(),
            message: "range must contain at least one commit".to_owned(),
        });
    }
    let records = linear_range(backend, range, base.oid.as_str(), head.clone())?;
    let against = backend.read_commit(against).map_err(VerifyError::Backend)?;
    let snapshot = backend
        .inspect(&against.oid, &base.oid)
        .map_err(VerifyError::Backend)?;
    Ok(VerifyInputs {
        base,
        head,
        against,
        records,
        snapshot,
    })
}

struct AuditedRecords {
    verified_commits: Vec<VerifiedCommit>,
    output_changes: BTreeMap<String, Vec<CommitPathChange>>,
    per_commit_changes: Vec<Vec<ChangedEntry>>,
}

fn audit_records<B: VcsBackend>(
    backend: &B,
    records: &[gitmonger_vcs::CommitRecord],
    source_paths: &BTreeSet<String>,
    require_good_signature: bool,
    findings: &mut Vec<Finding>,
) -> Result<AuditedRecords, VerifyError> {
    let mut output_changes = BTreeMap::<String, Vec<CommitPathChange>>::new();
    let mut per_commit_changes = Vec::new();
    let mut verified_commits = Vec::new();
    for (commit_index, record) in records.iter().enumerate() {
        let signature = backend
            .signature_state(&record.oid)
            .map_err(VerifyError::Backend)?;
        verified_commits.push(VerifiedCommit {
            oid: record.oid.clone(),
            signature,
        });
        append_signature_finding(
            findings,
            commit_index + 1,
            &record.oid,
            signature,
            require_good_signature,
        );
        let changes = commit_changes(backend, record)?;
        for change in &changes {
            if source_paths.contains(&change.path) {
                output_changes
                    .entry(change.path.clone())
                    .or_default()
                    .push(CommitPathChange {
                        commit: commit_index + 1,
                        before: change.before.clone(),
                        after: change.after.clone(),
                    });
            }
        }
        per_commit_changes.push(changes);
    }
    Ok(AuditedRecords {
        verified_commits,
        output_changes,
        per_commit_changes,
    })
}

fn parse_range(range: &str) -> Result<(&str, &str), VerifyError> {
    let mut parts = range.split("..");
    let Some(base) = parts.next() else {
        return Err(invalid_range(range, "range is empty"));
    };
    let Some(head) = parts.next() else {
        return Err(invalid_range(range, "expected exactly one separator"));
    };
    if parts.next().is_some() || base.is_empty() || head.is_empty() || range.contains("...") {
        return Err(invalid_range(
            range,
            "expected non-empty base and head with exactly one separator",
        ));
    }
    Ok((base, head))
}

fn invalid_range(range: &str, message: &str) -> VerifyError {
    VerifyError::InvalidRange {
        range: range.to_owned(),
        message: message.to_owned(),
    }
}

fn linear_range<B: VcsBackend>(
    backend: &B,
    range: &str,
    base_oid: &str,
    head_record: gitmonger_vcs::CommitRecord,
) -> Result<Vec<gitmonger_vcs::CommitRecord>, VerifyError> {
    let mut records = Vec::new();
    let mut seen = BTreeSet::new();
    let mut current = head_record;
    loop {
        if current.oid == base_oid {
            break;
        }
        if !seen.insert(current.oid.clone()) {
            return Err(VerifyError::NonLinearRange {
                range: range.to_owned(),
                message: format!("first-parent traversal repeated commit {}", current.oid),
            });
        }
        if current.parents.len() != 1 {
            return Err(VerifyError::NonLinearRange {
                range: range.to_owned(),
                message: format!(
                    "commit {} has {} parents; exactly one is required",
                    current.oid,
                    current.parents.len()
                ),
            });
        }
        let parent =
            current
                .parents
                .first()
                .cloned()
                .ok_or_else(|| VerifyError::NonLinearRange {
                    range: range.to_owned(),
                    message: format!("commit {} has no parent", current.oid),
                })?;
        records.push(current);
        current = backend.read_commit(&parent).map_err(VerifyError::Backend)?;
    }
    if records.is_empty() {
        return Err(invalid_range(
            range,
            "range must contain at least one commit",
        ));
    }
    records.reverse();
    Ok(records)
}

fn source_changes(changes: Vec<ChangedEntry>) -> BTreeMap<String, ChangedEntry> {
    changes
        .into_iter()
        .map(|change| (change.path.clone(), change))
        .collect()
}

fn commit_changes<B: VcsBackend>(
    backend: &B,
    record: &gitmonger_vcs::CommitRecord,
) -> Result<Vec<ChangedEntry>, VerifyError> {
    let parent = record
        .parents
        .first()
        .ok_or_else(|| VerifyError::NonLinearRange {
            range: record.oid.clone(),
            message: "range commit has no parent".to_owned(),
        })?;
    let parent_record = backend.read_commit(parent).map_err(VerifyError::Backend)?;
    let before = flatten_tree(backend, &parent_record.tree)?;
    let after = flatten_tree(backend, &record.tree)?;
    Ok(tree_changes(&before, &after))
}

fn flatten_tree<B: VcsBackend>(
    backend: &B,
    root: &str,
) -> Result<BTreeMap<String, TreeEntry>, VerifyError> {
    let mut entries = BTreeMap::new();
    let mut pending = Vec::new();
    pending
        .try_reserve(1)
        .map_err(|error| allocation_error(&format!("tree traversal stack: {error}")))?;
    pending.push((String::new(), root.to_owned()));
    let mut seen_trees = HashSet::new();
    while let Some((prefix, tree)) = pending.pop() {
        if seen_trees.contains(&tree) {
            return Err(VerifyError::InvalidTree {
                tree,
                message: "tree graph contains a cycle or duplicate subtree".to_owned(),
            });
        }
        let children = backend.read_tree(&tree).map_err(VerifyError::Backend)?;
        seen_trees
            .try_reserve(1)
            .map_err(|error| allocation_error(&format!("tree traversal set: {error}")))?;
        for (name, entry) in children {
            if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                return Err(VerifyError::InvalidTree {
                    tree: tree.clone(),
                    message: format!("tree entry name {name} is not an immediate name"),
                });
            }
            let path = join_tree_path(&prefix, &name, &tree)?;
            if is_tree_mode(entry.mode) {
                pending
                    .try_reserve(1)
                    .map_err(|error| allocation_error(&format!("tree traversal stack: {error}")))?;
                pending.push((path, entry.oid));
            } else if entries.insert(path.clone(), entry).is_some() {
                return Err(VerifyError::InvalidTree {
                    tree: tree.clone(),
                    message: format!("tree contains duplicate path {path}"),
                });
            }
        }
        seen_trees.insert(tree);
    }
    Ok(entries)
}

fn join_tree_path(prefix: &str, name: &str, tree: &str) -> Result<String, VerifyError> {
    let separator = usize::from(!prefix.is_empty());
    let capacity = prefix
        .len()
        .checked_add(separator)
        .and_then(|length| length.checked_add(name.len()))
        .ok_or_else(|| VerifyError::InvalidTree {
            tree: tree.to_owned(),
            message: "tree entry path length overflowed usize".to_owned(),
        })?;
    let mut path = String::new();
    path.try_reserve(capacity)
        .map_err(|error| allocation_error(&format!("tree entry path: {error}")))?;
    path.push_str(prefix);
    if !prefix.is_empty() {
        path.push('/');
    }
    path.push_str(name);
    Ok(path)
}

fn tree_changes(
    before: &BTreeMap<String, TreeEntry>,
    after: &BTreeMap<String, TreeEntry>,
) -> Vec<ChangedEntry> {
    let paths = before
        .keys()
        .chain(after.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    paths
        .into_iter()
        .filter_map(|path| {
            let old = before.get(&path);
            let new = after.get(&path);
            (old != new).then(|| ChangedEntry {
                path,
                before: old.cloned(),
                after: new.cloned(),
            })
        })
        .collect()
}

fn append_unknown_output_findings(
    findings: &mut Vec<Finding>,
    source_paths: &BTreeSet<String>,
    per_commit_changes: &[Vec<ChangedEntry>],
) {
    let mut unknown = BTreeSet::new();
    for changes in per_commit_changes {
        for change in changes {
            if !source_paths.contains(&change.path) {
                unknown.insert(change.path.clone());
            }
        }
    }
    for path in unknown {
        findings.push(finding(
            "coverage.unknown",
            Severity::Error,
            Some(path.clone()),
            None,
            format!("output history changes path {path} absent from net base..against diff"),
        ));
    }
}

#[derive(Clone, Debug)]
struct CommitPathChange {
    commit: usize,
    before: Option<TreeEntry>,
    after: Option<TreeEntry>,
}

fn audit_coverage<B: VcsBackend>(
    backend: &B,
    source_changes: &BTreeMap<String, ChangedEntry>,
    output_changes: &BTreeMap<String, Vec<CommitPathChange>>,
    findings: &mut Vec<Finding>,
) -> Result<(), VerifyError> {
    for (path, source) in source_changes {
        let Some(changes) = output_changes.get(path) else {
            findings.push(finding(
                "coverage.missing",
                Severity::Error,
                Some(path.clone()),
                None,
                format!("net-changed path {path} is absent from the output history"),
            ));
            continue;
        };
        if changes.len() == 1 {
            let Some(change) = changes.first() else {
                findings.push(finding(
                    "coverage.missing",
                    Severity::Error,
                    Some(path.clone()),
                    None,
                    format!("net-changed path {path} has an empty output transition"),
                ));
                continue;
            };
            if change.before != source.before || change.after != source.after {
                findings.push(finding(
                    "coverage.missing",
                    Severity::Error,
                    Some(path.clone()),
                    Some(change.commit),
                    format!(
                        "sole transition for {path} does not reproduce the complete net tree entry"
                    ),
                ));
            }
            continue;
        }

        if !is_regular_transition(source)
            || changes
                .iter()
                .any(|change| !is_regular_same_mode_transition(change))
        {
            findings.push(finding(
                "coverage.duplicate",
                Severity::Error,
                Some(path.clone()),
                None,
                format!(
                    "path {path} is touched {} times; binary, symlink, gitlink, or mode transitions require one whole-entry transition",
                    changes.len()
                ),
            ));
            continue;
        }

        let base_bytes = read_entry_bytes(backend, source.before.as_ref())?;
        let audit = audit_repeated_text(backend, &base_bytes, changes)?;
        if audit.overlap {
            findings.push(finding(
                "coverage.duplicate",
                Severity::Error,
                Some(path.clone()),
                audit.commit,
                format!(
                    "repeated path {path} has overlapping logical text hunks at stable base positions"
                ),
            ));
        }
    }
    Ok(())
}

fn is_regular_transition(change: &ChangedEntry) -> bool {
    let (Some(before), Some(after)) = (change.before.as_ref(), change.after.as_ref()) else {
        return false;
    };
    is_regular_mode(before.mode) && is_regular_mode(after.mode) && before.mode == after.mode
}

fn is_regular_same_mode_transition(change: &CommitPathChange) -> bool {
    let (Some(before), Some(after)) = (change.before.as_ref(), change.after.as_ref()) else {
        return false;
    };
    is_regular_mode(before.mode) && before.mode == after.mode
}

fn read_entry_bytes<B: VcsBackend>(
    backend: &B,
    entry: Option<&TreeEntry>,
) -> Result<Vec<u8>, VerifyError> {
    let Some(entry) = entry else {
        return Ok(Vec::new());
    };
    backend.read_blob(&entry.oid).map_err(VerifyError::Backend)
}

#[derive(Clone, Copy, Debug)]
struct StableSpan {
    start: usize,
    end: usize,
}

impl StableSpan {
    fn range(self) -> Range<usize> {
        self.start..self.end
    }
}

#[derive(Clone, Copy, Debug)]
struct RepeatedAudit {
    overlap: bool,
    commit: Option<usize>,
}

fn audit_repeated_text<B: VcsBackend>(
    backend: &B,
    base_bytes: &[u8],
    changes: &[CommitPathChange],
) -> Result<RepeatedAudit, VerifyError> {
    let base_line_count = gitmonger_vcs::line_count(base_bytes);
    let mut scripts = Vec::new();
    scripts
        .try_reserve(changes.len())
        .map_err(|error| allocation_error(&format!("stable hunk scripts: {error}")))?;
    for change in changes {
        let before = read_entry_bytes(backend, change.before.as_ref())?;
        let after = read_entry_bytes(backend, change.after.as_ref())?;
        let edits = match gitmonger_vcs::line_edits(&before, &after) {
            Ok(edits) => edits,
            Err(gitmonger_vcs::DiffError::Binary) => {
                return Ok(RepeatedAudit {
                    overlap: true,
                    commit: Some(change.commit),
                });
            }
            Err(gitmonger_vcs::DiffError::Resources { message }) => {
                return Err(VerifyError::Resources { message });
            }
        };
        scripts.push(edits);
    }
    audit_stable_scripts(base_line_count, &scripts)
}

fn audit_stable_scripts(
    base_line_count: usize,
    scripts: &[Vec<TextEdit>],
) -> Result<RepeatedAudit, VerifyError> {
    let mut labels = Vec::new();
    labels.try_reserve(base_line_count).map_err(|error| {
        allocation_error(&format!("stable line labels ({base_line_count}): {error}"))
    })?;
    for line in 0..base_line_count {
        labels.push(StableSpan {
            start: line,
            end: line.saturating_add(1),
        });
    }
    let mut prior_hunks = Vec::<StableSpan>::new();
    let mut overlap_commit = None;
    for (commit_offset, edits) in scripts.iter().enumerate() {
        let mut next = Vec::new();
        let Some(removed) = edits.iter().try_fold(0usize, |sum, edit| {
            sum.checked_add(edit.before_end.saturating_sub(edit.before_start))
        }) else {
            return Ok(RepeatedAudit {
                overlap: true,
                commit: Some(commit_offset + 1),
            });
        };
        let Some(inserted) = edits.iter().try_fold(0usize, |sum, edit| {
            sum.checked_add(edit.after_end.saturating_sub(edit.after_start))
        }) else {
            return Ok(RepeatedAudit {
                overlap: true,
                commit: Some(commit_offset + 1),
            });
        };
        let replacement_capacity = labels
            .len()
            .saturating_sub(removed)
            .saturating_add(inserted);
        next.try_reserve(replacement_capacity)
            .map_err(|error| allocation_error(&format!("stable line replacement: {error}")))?;
        let mut cursor = 0usize;
        let mut current_hunks = Vec::new();
        current_hunks
            .try_reserve(edits.len())
            .map_err(|error| allocation_error(&format!("stable hunk spans: {error}")))?;
        for edit in edits {
            if edit.before_start < cursor
                || edit.before_start > edit.before_end
                || edit.before_end > labels.len()
                || edit.after_start > edit.after_end
            {
                return Ok(RepeatedAudit {
                    overlap: true,
                    commit: Some(commit_offset + 1),
                });
            }
            let Some(unchanged) = labels.get(cursor..edit.before_start) else {
                return Ok(RepeatedAudit {
                    overlap: true,
                    commit: Some(commit_offset + 1),
                });
            };
            next.extend_from_slice(unchanged);
            let span =
                stable_hunk_span(&labels, edit.before_start..edit.before_end, base_line_count);
            if prior_hunks
                .iter()
                .any(|previous| gitmonger_vcs::spans_overlap(previous.range(), span.range()))
            {
                overlap_commit.get_or_insert(commit_offset + 1);
            }
            current_hunks.push(span);
            let after_count = edit.after_end.saturating_sub(edit.after_start);
            next.extend(std::iter::repeat_n(span, after_count));
            cursor = edit.before_end;
        }
        let Some(unchanged) = labels.get(cursor..labels.len()) else {
            return Ok(RepeatedAudit {
                overlap: true,
                commit: Some(commit_offset + 1),
            });
        };
        next.extend_from_slice(unchanged);
        labels = next;
        prior_hunks
            .try_reserve(current_hunks.len())
            .map_err(|error| allocation_error(&format!("prior hunk spans: {error}")))?;
        prior_hunks.extend(current_hunks);
    }
    Ok(RepeatedAudit {
        overlap: overlap_commit.is_some(),
        commit: overlap_commit,
    })
}

fn stable_hunk_span(
    labels: &[StableSpan],
    range: Range<usize>,
    base_line_count: usize,
) -> StableSpan {
    if range.start < range.end {
        let Some(mut span) = labels.get(range.start).copied() else {
            return StableSpan {
                start: base_line_count,
                end: base_line_count,
            };
        };
        let Some(rest) = labels.get(range.start.saturating_add(1)..range.end) else {
            return span;
        };
        for label in rest {
            span.start = span.start.min(label.start);
            span.end = span.end.max(label.end);
        }
        return span;
    }
    if range.start > 0 && range.start <= labels.len() {
        let Some(left) = labels.get(range.start - 1).copied() else {
            return StableSpan {
                start: base_line_count,
                end: base_line_count,
            };
        };
        if range.start < labels.len() {
            let Some(right) = labels.get(range.start).copied() else {
                return StableSpan {
                    start: base_line_count,
                    end: base_line_count,
                };
            };
            if left.start == right.start && left.end == right.end {
                return left;
            }
            let point = left.end.min(right.start);
            return StableSpan {
                start: point,
                end: point,
            };
        }
        return StableSpan {
            start: left.end,
            end: left.end,
        };
    }
    if let Some(first) = labels.first() {
        return StableSpan {
            start: first.start,
            end: first.start,
        };
    }
    StableSpan {
        start: base_line_count,
        end: base_line_count,
    }
}

fn allocation_error(message: &str) -> VerifyError {
    VerifyError::Resources {
        message: format!("could not allocate bounded verification state: {message}"),
    }
}

fn append_signature_finding(
    findings: &mut Vec<Finding>,
    unit: usize,
    oid: &str,
    status: char,
    strict: bool,
) {
    let disposition = classify_signature(status, strict);
    let (severity, detail) = match disposition {
        SignatureDisposition::Good => return,
        SignatureDisposition::Warning => (
            Severity::Warn,
            "signature is present but Git cannot establish good validity",
        ),
        SignatureDisposition::Error => (
            Severity::Error,
            if status == 'N' {
                "commit is unsigned"
            } else if status == 'B' {
                "commit has a bad signature"
            } else if strict {
                "strict mode requires signature status G"
            } else {
                "unknown or invalid signature status"
            },
        ),
    };
    findings.push(finding(
        "verify.signature",
        severity,
        None,
        Some(unit),
        format!("commit {oid} reports signature status {status}: {detail}"),
    ));
}

fn audit_provenance<B: VcsBackend>(
    backend: &B,
    against: &gitmonger_vcs::CommitRecord,
    base: &gitmonger_vcs::CommitRecord,
    records: &[gitmonger_vcs::CommitRecord],
    per_commit_changes: &[Vec<ChangedEntry>],
    findings: &mut Vec<Finding>,
) -> Result<(), VerifyError> {
    let ref_name = format!("refs/gitmonger/plans/{}", against.oid);
    let Some(plan_oid) = backend.ref_value(&ref_name).map_err(VerifyError::Backend)? else {
        return Ok(());
    };
    let mut drift = Vec::new();
    let plan_commit = match backend.read_commit(&plan_oid) {
        Ok(commit) => commit,
        Err(error) => {
            drift.push(format!(
                "provenance ref does not name a readable commit: {error}"
            ));
            append_plan_drift(findings, drift);
            return Ok(());
        }
    };
    let entries = match backend.read_tree(&plan_commit.tree) {
        Ok(entries) => entries,
        Err(error) => {
            drift.push(format!("provenance tree is unreadable: {error}"));
            append_plan_drift(findings, drift);
            return Ok(());
        }
    };
    if entries.len() != 1
        || entries
            .first()
            .is_none_or(|(path, entry)| path != "plan.toml" || entry.mode != 0o100_644)
    {
        drift.push("provenance tree must contain exactly one regular plan.toml".to_owned());
        append_plan_drift(findings, drift);
        return Ok(());
    }
    let Some((_, plan_entry)) = entries.first() else {
        drift.push("provenance tree has no plan.toml entry".to_owned());
        append_plan_drift(findings, drift);
        return Ok(());
    };
    let bytes = match backend.read_blob(&plan_entry.oid) {
        Ok(bytes) => bytes,
        Err(error) => {
            drift.push(format!("plan.toml blob is unreadable: {error}"));
            append_plan_drift(findings, drift);
            return Ok(());
        }
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) => {
            drift.push(format!("plan.toml is not UTF-8: {error}"));
            append_plan_drift(findings, drift);
            return Ok(());
        }
    };
    let plan = match model::parse(text, PlanFormat::Toml) {
        Ok(plan) => plan,
        Err(error) => {
            drift.push(format!("plan.toml is not a valid canonical plan: {error}"));
            append_plan_drift(findings, drift);
            return Ok(());
        }
    };
    let catalog = match backend.inspect(&plan.meta.target, &plan.meta.base) {
        Ok(snapshot) => match crate::hunks::Catalog::read(backend, &snapshot) {
            Ok(catalog) => Some(catalog),
            Err(error) => {
                drift.push(format!("plan endpoint hunk catalog is unreadable: {error}"));
                None
            }
        },
        Err(error) => {
            drift.push(format!(
                "plan endpoint hunk catalog cannot be built: {error}"
            ));
            None
        }
    };
    compare_plan(
        backend,
        &plan,
        (against, base),
        records,
        per_commit_changes,
        catalog.as_ref(),
        &mut drift,
    );
    if !drift.is_empty() {
        append_plan_drift(findings, drift);
    }
    Ok(())
}

fn compare_plan<B: VcsBackend>(
    backend: &B,
    plan: &Plan,
    range: (&gitmonger_vcs::CommitRecord, &gitmonger_vcs::CommitRecord),
    records: &[gitmonger_vcs::CommitRecord],
    per_commit_changes: &[Vec<ChangedEntry>],
    catalog: Option<&crate::hunks::Catalog>,
    drift: &mut Vec<String>,
) {
    let (against, base) = range;
    let target_matches = if plan.meta.target == against.oid {
        true
    } else {
        backend
            .read_commit(&plan.meta.target)
            .map(|commit| commit.oid == against.oid)
            .unwrap_or(false)
    };
    if !target_matches {
        drift.push(format!(
            "plan target {} does not resolve to against commit {}",
            plan.meta.target, against.oid
        ));
    }
    let base_matches = if plan.meta.base == "auto" {
        against
            .parents
            .first()
            .is_some_and(|parent| parent == &base.oid)
    } else {
        backend
            .read_commit(&plan.meta.base)
            .map(|commit| commit.oid == base.oid)
            .unwrap_or(false)
    };
    if !base_matches {
        drift.push(format!(
            "plan base {} does not resolve to range base {}",
            plan.meta.base, base.oid
        ));
    }
    if plan.units.len() != records.len() {
        drift.push(format!(
            "plan contains {} units but output range contains {} commits",
            plan.units.len(),
            records.len()
        ));
    }
    let mut selected = BTreeMap::new();
    for (index, (unit, record)) in plan.units.iter().zip(records).enumerate() {
        let (subject, body) = split_commit_message(&record.message);
        if unit.message != subject || unit.body.as_deref().unwrap_or_default() != body {
            drift.push(format!(
                "unit {} message or body differs from commit {}",
                index + 1,
                record.oid
            ));
        }
        let expected = unit_paths(unit);
        let actual = per_commit_changes
            .get(index)
            .into_iter()
            .flatten()
            .map(|change| change.path.clone())
            .collect::<BTreeSet<_>>();
        if expected != actual {
            drift.push(format!(
                "unit {} path grouping differs from commit {}",
                index + 1,
                record.oid
            ));
        }
        let Some(catalog) = catalog else {
            continue;
        };
        let edits = match crate::apply::hunk_edits(catalog, unit, &mut selected) {
            Ok(edits) => edits,
            Err(error) => {
                drift.push(format!(
                    "unit {} hunk grouping cannot be reconstructed for commit {}: {error}",
                    index + 1,
                    record.oid
                ));
                continue;
            }
        };
        let changes = per_commit_changes.get(index).map_or(&[][..], Vec::as_slice);
        for edit in &edits {
            compare_hunk_edit(backend, index + 1, record, edit, changes, drift);
        }
    }
}

fn compare_hunk_edit<B: VcsBackend>(
    backend: &B,
    unit: usize,
    record: &gitmonger_vcs::CommitRecord,
    edit: &HunkEdit,
    actual_changes: &[ChangedEntry],
    drift: &mut Vec<String>,
) {
    let Some(actual_change) = actual_changes
        .iter()
        .find(|change| change.path == edit.path)
    else {
        drift.push(format!(
            "unit {unit} hunk path {} is absent from commit {}",
            edit.path, record.oid
        ));
        return;
    };
    match (&edit.bytes, actual_change.after.as_ref()) {
        (None, None) => {}
        (None, Some(_)) => drift.push(format!(
            "unit {unit} hunk path {} should be deleted in commit {}",
            edit.path, record.oid
        )),
        (Some(_), None) => drift.push(format!(
            "unit {unit} hunk path {} is unexpectedly deleted in commit {}",
            edit.path, record.oid
        )),
        (Some(expected), Some(after)) => {
            if after.mode != edit.mode {
                drift.push(format!(
                    "unit {unit} hunk path {} has mode {:o}, expected {:o} in commit {}",
                    edit.path, after.mode, edit.mode, record.oid
                ));
                return;
            }
            match backend.read_blob(&after.oid) {
                Ok(actual_bytes) if actual_bytes == *expected => {}
                Ok(_) => drift.push(format!(
                    "unit {unit} hunk path {} blob differs from cumulative hunk reconstruction in commit {}",
                    edit.path, record.oid
                )),
                Err(error) => drift.push(format!(
                    "unit {unit} hunk path {} blob is unreadable in commit {}: {error}",
                    edit.path, record.oid
                )),
            }
        }
    }
}

fn unit_paths(unit: &crate::model::Unit) -> BTreeSet<String> {
    unit.paths
        .iter()
        .cloned()
        .chain(unit.hunks.iter().map(|hunk| hunk.path.clone()))
        .collect()
}

fn split_commit_message(message: &str) -> (String, String) {
    let message = message.trim_end_matches(['\r', '\n']);
    let Some((subject, body)) = message.split_once('\n') else {
        return (message.to_owned(), String::new());
    };
    (
        subject.trim_end_matches('\r').to_owned(),
        body.strip_prefix('\n').unwrap_or(body).to_owned(),
    )
}

fn append_plan_drift(findings: &mut Vec<Finding>, details: Vec<String>) {
    let mut message = String::from("recorded plan differs from audited history");
    for detail in details {
        let _ = write!(message, "; {detail}");
    }
    findings.push(finding(
        "verify.plan_drift",
        Severity::Warn,
        None,
        None,
        message,
    ));
}

fn is_tree_mode(mode: u32) -> bool {
    mode & 0o170_000 == 0o040_000
}

fn is_regular_mode(mode: u32) -> bool {
    mode & 0o170_000 == 0o100_000
}

fn finding(
    code: &str,
    severity: Severity,
    path: Option<String>,
    unit: Option<usize>,
    message: String,
) -> Finding {
    Finding {
        code: code.to_owned(),
        severity,
        path,
        unit,
        message,
    }
}

fn has_error_code(findings: &[Finding], prefix: &str) -> bool {
    findings
        .iter()
        .any(|finding| finding.severity == Severity::Error && finding.code.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::{VerifyOptions, VerifyReport, parse_range, split_commit_message};
    use crate::check::{Finding, Severity, Summary};
    use gitmonger_fixtures::GitRepository;
    use gitmonger_vcs::{RefEdit, Storage, TextEdit, VcsBackend, Writer};

    const BASE_TIME: i64 = 1_700_000_000;

    fn split_history(overlapping: bool) -> (GitRepository, String, String, String) {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("src/data.txt", b"a\nb\nc\nd\n")
            .expect("base file");
        repository.add_all().expect("stage base");
        let base = repository
            .commit_at("fixture: base", BASE_TIME)
            .expect("base commit");

        repository
            .write_file(
                "src/data.txt",
                if overlapping {
                    b"Z\nb\nc\nD\n"
                } else {
                    b"A\nb\nc\nD\n"
                },
            )
            .expect("against file");
        repository.add_all().expect("stage against");
        let against = repository
            .commit_at("fixture: against", BASE_TIME + 1)
            .expect("against commit");

        repository
            .git(&["checkout", "--quiet", "-b", "split", &base])
            .expect("split branch");
        repository
            .write_file("src/data.txt", b"A\nb\nc\nd\n")
            .expect("first split file");
        repository.add_all().expect("stage first split");
        repository
            .commit_at("fixture: first", BASE_TIME + 2)
            .expect("first split commit");
        if overlapping {
            repository
                .write_file("src/data.txt", b"Z\nb\nc\nd\n")
                .expect("overlapping split file");
            repository.add_all().expect("stage overlap");
            repository
                .commit_at("fixture: overlap", BASE_TIME + 3)
                .expect("overlap commit");
        }
        repository
            .write_file(
                "src/data.txt",
                if overlapping {
                    b"Z\nb\nc\nD\n"
                } else {
                    b"A\nb\nc\nD\n"
                },
            )
            .expect("last split file");
        repository.add_all().expect("stage last split");
        let head = repository
            .commit_at("fixture: last", BASE_TIME + 4)
            .expect("last split commit");
        (repository, base, head, against)
    }

    fn install_plan_ref(
        repository: &GitRepository,
        target: &str,
        text: &str,
        expected: Option<&str>,
    ) -> String {
        let mut writer = Writer::open(repository.path(), Storage::Persistent).expect("writer");
        let committer = writer.runner().expect("fixture committer");
        let plan_oid = writer
            .store_plan(target, text, &committer)
            .expect("plan commit");
        writer
            .edit_refs(
                &[RefEdit {
                    name: format!("refs/gitmonger/plans/{target}"),
                    expected: expected.map(str::to_owned),
                    new: Some(plan_oid.clone()),
                }],
                &committer,
            )
            .expect("plan ref");
        plan_oid
    }

    #[test]
    fn range_parser_requires_one_nonempty_separator() {
        assert!(matches!(parse_range("base..head"), Ok(("base", "head"))));
        for range in ["", "base", "..head", "base..", "base...head", "a..b..c"] {
            assert!(parse_range(range).is_err(), "{range}");
        }
    }

    #[test]
    fn commit_message_split_matches_subject_and_optional_body() {
        assert_eq!(
            split_commit_message("subject\n\nbody\n"),
            ("subject".to_owned(), "body".to_owned())
        );
        assert_eq!(
            split_commit_message("subject"),
            ("subject".to_owned(), String::new())
        );
    }

    #[test]
    fn report_exit_precedence_is_repo_then_verify_then_coverage() {
        let make = |code: &str| Finding {
            code: code.to_owned(),
            severity: Severity::Error,
            path: None,
            unit: None,
            message: String::new(),
        };
        let base = VerifyReport {
            gate: None,
            findings: vec![make("coverage.duplicate")],
            summary: Summary {
                units: 1,
                paths: 1,
                assigned: 1,
            },
            base: "b".to_owned(),
            head: "h".to_owned(),
            against: "a".to_owned(),
            tree: "t".to_owned(),
            commits: Vec::new(),
            matches: false,
        };
        assert_eq!(base.exit_code(), 2);
        let mut verify = base.clone();
        verify.findings.push(make("verify.tree_mismatch"));
        assert_eq!(verify.exit_code(), 4);
        let mut repo = verify;
        repo.findings.push(make("repo.invalid_revision"));
        assert_eq!(repo.exit_code(), 5);
    }

    #[test]
    fn options_default_to_non_strict_signatures() {
        assert!(!VerifyOptions::default().require_good_signature);
    }

    #[test]
    fn repeated_disjoint_text_hunks_use_stable_base_positions() {
        let scripts = vec![
            vec![TextEdit {
                before_start: 0,
                before_end: 1,
                after_start: 0,
                after_end: 1,
            }],
            vec![TextEdit {
                before_start: 3,
                before_end: 4,
                after_start: 3,
                after_end: 4,
            }],
        ];
        let audit = super::audit_stable_scripts(4, &scripts).expect("bounded audit");
        assert!(!audit.overlap);
    }

    #[test]
    fn repeated_overlapping_text_hunks_are_duplicate_coverage() {
        let scripts = vec![
            vec![TextEdit {
                before_start: 0,
                before_end: 1,
                after_start: 0,
                after_end: 1,
            }],
            vec![TextEdit {
                before_start: 0,
                before_end: 1,
                after_start: 0,
                after_end: 1,
            }],
        ];
        let audit = super::audit_stable_scripts(2, &scripts).expect("bounded audit");
        assert!(audit.overlap);
        assert_eq!(audit.commit, Some(2));
    }

    #[test]
    fn foreign_verify_reports_disjoint_coverage_and_unsigned_status() {
        let (repository, base, head, against) = split_history(false);
        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("foreign verify");
        assert!(
            report
                .findings
                .iter()
                .all(|finding| finding.code != "coverage.duplicate")
        );
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "verify.signature")
        );
        assert_eq!(report.exit_code(), 4);
    }

    #[test]
    fn foreign_verify_reports_overlapping_repeated_path() {
        let (repository, base, head, against) = split_history(true);
        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("foreign verify");
        assert!(report.findings.iter().any(|finding| {
            finding.code == "coverage.duplicate" && finding.path.as_deref() == Some("src/data.txt")
        }));
        assert_eq!(report.exit_code(), 4);
    }

    #[test]
    fn foreign_verify_reports_tree_mismatch_without_requiring_clean_head() {
        let (repository, base, head, _against) = split_history(false);
        repository
            .write_file("src/data.txt", b"working copy is dirty\n")
            .expect("dirty tracked file");
        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &base,
            &VerifyOptions::default(),
        )
        .expect("foreign verify");
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "verify.tree_mismatch")
        );
        assert_eq!(report.exit_code(), 4);
    }

    #[test]
    fn foreign_verify_rejects_repeated_mode_transition() {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("src/data.txt", b"base\n")
            .expect("base file");
        repository.add_all().expect("stage base");
        let base = repository
            .commit_at("fixture: base", BASE_TIME)
            .expect("base commit");

        repository
            .set_executable("src/data.txt")
            .expect("target mode");
        repository
            .write_file("src/data.txt", b"target\n")
            .expect("target file");
        repository.add_all().expect("stage target");
        let against = repository
            .commit_at("fixture: against", BASE_TIME + 1)
            .expect("target commit");

        repository
            .git(&["checkout", "--quiet", "-b", "split", &base])
            .expect("split branch");
        repository
            .set_executable("src/data.txt")
            .expect("split mode");
        repository.add_all().expect("stage mode");
        repository
            .commit_at("fixture: mode", BASE_TIME + 2)
            .expect("mode commit");
        repository
            .write_file("src/data.txt", b"target\n")
            .expect("split content");
        repository.add_all().expect("stage content");
        let head = repository
            .commit_at("fixture: content", BASE_TIME + 3)
            .expect("content commit");

        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("foreign verify");
        assert!(report.findings.iter().any(|finding| {
            finding.code == "coverage.duplicate" && finding.path.as_deref() == Some("src/data.txt")
        }));
    }

    #[cfg(unix)]
    #[test]
    fn foreign_verify_rejects_repeated_symlink_transition() {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("src/data.txt", b"base\n")
            .expect("base file");
        repository.add_all().expect("stage base");
        let base = repository
            .commit_at("fixture: base", BASE_TIME)
            .expect("base commit");

        repository
            .remove_file("src/data.txt")
            .expect("remove target file");
        repository
            .symlink(std::path::Path::new("target-a"), "src/data.txt")
            .expect("target link");
        repository.add_all().expect("stage target link");
        let against = repository
            .commit_at("fixture: against", BASE_TIME + 1)
            .expect("target commit");

        repository
            .git(&["checkout", "--quiet", "-b", "split", &base])
            .expect("split branch");
        repository
            .remove_file("src/data.txt")
            .expect("remove split file");
        repository
            .symlink(std::path::Path::new("target-a"), "src/data.txt")
            .expect("first split link");
        repository.add_all().expect("stage first link");
        repository
            .commit_at("fixture: link one", BASE_TIME + 2)
            .expect("first link commit");
        repository
            .remove_file("src/data.txt")
            .expect("remove first link");
        repository
            .symlink(std::path::Path::new("target-b"), "src/data.txt")
            .expect("second split link");
        repository.add_all().expect("stage second link");
        let head = repository
            .commit_at("fixture: link two", BASE_TIME + 3)
            .expect("second link commit");

        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("foreign verify");
        assert!(report.findings.iter().any(|finding| {
            finding.code == "coverage.duplicate" && finding.path.as_deref() == Some("src/data.txt")
        }));
    }

    #[test]
    fn foreign_verify_rejects_merge_range_as_repository_error() {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("base.txt", b"base\n")
            .expect("base file");
        repository.add_all().expect("stage base");
        let base = repository
            .commit_at("fixture: base", BASE_TIME)
            .expect("base commit");
        repository
            .write_file("main.txt", b"main\n")
            .expect("main file");
        repository.add_all().expect("stage main");
        repository
            .commit_at("fixture: main", BASE_TIME + 1)
            .expect("main commit");
        repository
            .git(&["checkout", "--quiet", "-b", "side", &base])
            .expect("side branch");
        repository
            .write_file("side.txt", b"side\n")
            .expect("side file");
        repository.add_all().expect("stage side");
        repository
            .commit_at("fixture: side", BASE_TIME + 2)
            .expect("side commit");
        repository
            .git(&["checkout", "--quiet", "main"])
            .expect("main branch");
        repository
            .git(&["merge", "--quiet", "--no-ff", "--no-edit", "side"])
            .expect("merge commit");
        let head = repository.head_oid().expect("merge head");

        let error = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &head,
            &VerifyOptions::default(),
        )
        .expect_err("merge range must fail");
        assert_eq!(error.code(), "repo.non_linear_range");
        assert_eq!(error.exit_code(), 5);
    }

    #[test]
    fn foreign_verify_rejects_non_ancestor_range_as_repository_error() {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("base.txt", b"base\n")
            .expect("base file");
        repository.add_all().expect("stage base");
        let _base = repository
            .commit_at("fixture: base", BASE_TIME)
            .expect("base commit");
        repository
            .write_file("head.txt", b"head\n")
            .expect("head file");
        repository.add_all().expect("stage head");
        let head = repository
            .commit_at("fixture: head", BASE_TIME + 1)
            .expect("head commit");
        repository
            .git(&["checkout", "--quiet", "--orphan", "unrelated"])
            .expect("orphan branch");
        repository
            .git(&["rm", "--quiet", "-r", "--cached", "."])
            .expect("clear orphan index");
        repository
            .remove_file("base.txt")
            .expect("remove base file");
        repository
            .remove_file("head.txt")
            .expect("remove head file");
        repository
            .write_file("other.txt", b"other\n")
            .expect("other file");
        repository.add_all().expect("stage other");
        let unrelated = repository
            .commit_at("fixture: unrelated", BASE_TIME + 2)
            .expect("unrelated commit");
        repository
            .git(&["checkout", "--quiet", "main"])
            .expect("restore main");

        let error = super::verify(
            repository.path(),
            &format!("{unrelated}..{head}"),
            &head,
            &VerifyOptions::default(),
        )
        .expect_err("non-ancestor range must fail");
        assert_eq!(error.code(), "repo.non_linear_range");
        assert_eq!(error.exit_code(), 5);
    }

    #[test]
    fn foreign_verify_checks_matching_and_drifting_plan_provenance() {
        let (repository, base, head, against) = split_history(false);
        let plan = format!(
            "[meta]\ntarget = \"{against}\"\nbase = \"{base}\"\n\n[[unit]]\nmessage = \"fixture: first\"\npaths = [\"src/data.txt\"]\n\n[[unit]]\nmessage = \"fixture: last\"\npaths = [\"src/data.txt\"]\n"
        );
        let plan_oid = install_plan_ref(&repository, &against, &plan, None);
        let matching = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("matching provenance");
        assert!(
            !matching
                .findings
                .iter()
                .any(|finding| finding.code == "verify.plan_drift")
        );

        let drifted_plan = plan.replace("fixture: last", "fixture: changed");
        install_plan_ref(&repository, &against, &drifted_plan, Some(&plan_oid));
        let drifted = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("drifted provenance");
        assert!(
            drifted
                .findings
                .iter()
                .any(|finding| finding.code == "verify.plan_drift")
        );
    }

    #[test]
    fn foreign_verify_accepts_dirty_detached_readonly_state() {
        let (repository, base, head, against) = split_history(false);
        repository
            .write_file("untracked.txt", b"dirty\n")
            .expect("untracked file");
        repository
            .git(&["checkout", "--quiet", "--detach", &head])
            .expect("detach head");
        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("dirty detached verify");
        assert!(
            !report
                .findings
                .iter()
                .any(|finding| finding.code.starts_with("repo."))
        );
        assert!(
            !report
                .findings
                .iter()
                .any(|finding| finding.code == "verify.tree_mismatch")
        );
    }
}
