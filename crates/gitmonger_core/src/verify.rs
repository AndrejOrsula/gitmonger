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
#[cfg(test)]
use crate::limits::MAX_COMMIT_OBJECT_BYTES;
use crate::limits::{
    MAX_DESCENDANT_COMMITS, MAX_OUTPUT_COMMITS, MAX_PROVENANCE_PLAN_BYTES,
    MAX_REPEATED_TEXT_BLOB_BYTES, MAX_REPEATED_TEXT_PROOF_BYTES, MAX_SPLIT_COMMITS,
    MAX_TREE_ENTRY_VISITS, MAX_TREE_EVIDENCE_BYTES, MAX_TREE_OBJECT_BYTES,
};
use crate::model::{self, Plan, PlanFormat};
use crate::signature::{SignatureDisposition, classify_verify_signature};
use crate::util::same_non_signature_headers;
use gitmonger_vcs::inspect::{RangeSyntax, range_syntax};
use gitmonger_vcs::{
    BackendError, ChangedEntry, HunkEdit, Storage, TextEdit, TreeEntry, VcsBackend, Writer,
};

mod repeated_text;

const REPARENT_PREFIX: &str = "refs/gitmonger/reparents/";
const TREE_EVIDENCE_OVERHEAD: usize = 32;

/// Options controlling foreign-history verification.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VerifyOptions {
    /// Require every commit to have Git status G.
    pub require_good_signature: bool,
    /// Permit unsigned commits, reporting them as warnings.
    pub allow_unsigned: bool,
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
    if options.allow_unsigned && options.require_good_signature {
        return Err(VerifyError::Usage {
            message: "--allow-unsigned conflicts with --require-good-signature".to_owned(),
        });
    }
    if options.gate.is_some() {
        return Err(VerifyError::Usage {
            message: "gated verification requires the repository-backed verify entry point"
                .to_owned(),
        });
    }
    let inputs = load_inputs(backend, range, against)?;
    let receipt = discover_reparent_receipt(
        backend,
        &inputs.against_oid,
        &inputs.head_oid,
        &inputs.base.oid,
        inputs.retained_commit_bytes,
    )?;
    let receipt_error = receipt.as_ref().and_then(|receipt| receipt.error.clone());
    let has_reparent_plan = receipt
        .as_ref()
        .is_some_and(|receipt| receipt.plan.is_some());
    if !has_reparent_plan && inputs.records.len() > MAX_SPLIT_COMMITS {
        return Err(VerifyError::Resources {
            message: format!(
                "verification output contains {} split units; limit is {MAX_SPLIT_COMMITS}",
                inputs.records.len()
            ),
        });
    }
    if let Some(receipt) = receipt
        && let Some(plan) = receipt.plan.clone()
    {
        return verify_reparent_with_backend(backend, inputs, receipt, &plan, options);
    }
    verify_ordinary_with_backend(backend, inputs, receipt_error, options)
}

fn verify_ordinary_with_backend<B: VcsBackend>(
    backend: &B,
    inputs: VerifyInputs,
    receipt_error: Option<String>,
    options: &VerifyOptions,
) -> Result<VerifyReport, VerifyError> {
    let source_changes = source_changes(inputs.snapshot.changes);
    let source_paths = source_changes.keys().cloned().collect::<BTreeSet<_>>();
    let mut findings = Vec::new();
    if let Some(error) = receipt_error {
        findings.push(finding(
            "verify.plan_drift",
            Severity::Warn,
            None,
            None,
            format!("matching reparent receipt is unreadable: {error}"),
        ));
    }
    let audited = audit_records(
        backend,
        &inputs.records,
        &source_paths,
        options.require_good_signature,
        options.allow_unsigned,
        None,
        &mut findings,
    )?;
    let output_changes = audited.output_changes;
    let per_commit_changes = audited.per_commit_changes;
    let mut retained = RetainedEvidenceBudget {
        bytes: audited.evidence_bytes,
    };
    append_unknown_output_findings(
        &mut findings,
        &source_paths,
        &per_commit_changes,
        &mut retained,
    )?;
    audit_coverage(backend, &source_changes, &output_changes, &mut findings)?;

    if inputs.head_tree != inputs.against_tree {
        findings.push(finding(
            "verify.tree_mismatch",
            Severity::Error,
            None,
            None,
            format!(
                "range head tree {} does not match against tree {}",
                inputs.head_tree, inputs.against_tree
            ),
        ));
    }

    audit_provenance(
        backend,
        &inputs.against_oid,
        &inputs.base,
        &inputs.records,
        &per_commit_changes,
        &mut findings,
        inputs.retained_commit_bytes,
    )?;

    sort_findings(&mut findings);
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
        head: inputs.head_oid,
        against: inputs.against_oid,
        tree: inputs.head_tree,
        commits: audited.verified_commits,
        matches: false,
    };
    report.matches = report.exit_code() == 0;
    Ok(report)
}

fn verify_reparent_with_backend<B: VcsBackend>(
    backend: &B,
    inputs: VerifyInputs,
    receipt: ReparentReceipt,
    plan: &Plan,
    options: &VerifyOptions,
) -> Result<VerifyReport, VerifyError> {
    let split_count = plan.units.len();
    if split_count > MAX_SPLIT_COMMITS {
        return Err(VerifyError::Resources {
            message: format!(
                "captured reparent plan contains {split_count} split units; limit is {MAX_SPLIT_COMMITS}"
            ),
        });
    }
    let (split_snapshot, source_target_oid, source_suffix) =
        reparent_source_records(backend, &inputs, plan)?;
    let mut findings = Vec::new();
    validate_reparent_counts(
        split_count,
        source_suffix.oids.len(),
        inputs.records.len(),
        &mut findings,
    )?;
    let audit = audit_reparent_outputs(
        backend,
        &inputs,
        &split_snapshot,
        split_count,
        &source_suffix,
        options,
        &mut findings,
    )?;
    let prefix_per_commit = audit
        .audited
        .per_commit_changes
        .get(..split_count)
        .unwrap_or(&[]);
    let source_target = backend
        .read_commit(&source_target_oid)
        .map_err(VerifyError::Backend)?;
    let source_target_bytes = validate_commit_record(&source_target)?;
    ensure_source_record_budget(&inputs, &source_target.oid, source_target_bytes)?;
    append_reparent_plan_findings(
        backend,
        &ReparentPlanContext {
            plan,
            split_snapshot: &split_snapshot,
            source_target: &source_target,
            inputs: &inputs,
            split_count,
            prefix_per_commit,
        },
        receipt.error,
        &mut findings,
    );
    sort_findings(&mut findings);
    let mut report = reparent_report(inputs, findings, audit);
    report.matches = report.exit_code() == 0;
    Ok(report)
}

fn reparent_source_records<B: VcsBackend>(
    backend: &B,
    inputs: &VerifyInputs,
    plan: &Plan,
) -> Result<(gitmonger_vcs::Snapshot, String, SourceSuffix), VerifyError> {
    let split_snapshot = backend
        .inspect(&plan.meta.target, &plan.meta.base)
        .map_err(VerifyError::Backend)?;
    let (source_target_oid, source_target_bytes) = {
        let source_target = backend
            .read_commit(&split_snapshot.target)
            .map_err(VerifyError::Backend)?;
        let bytes = validate_commit_record(&source_target)?;
        (source_target.oid.clone(), bytes)
    };
    ensure_source_record_budget(inputs, &source_target_oid, source_target_bytes)?;
    let mut output_oids = HashSet::new();
    output_oids
        .try_reserve(inputs.records.len())
        .map_err(|error| allocation_error(&format!("reparent output OIDs: {error}")))?;
    output_oids.extend(inputs.records.iter().map(|record| record.oid.as_str()));
    let source_suffix = reparent_source_suffix(
        backend,
        &source_target_oid,
        &inputs.against_oid,
        inputs.retained_commit_bytes,
        &output_oids,
    )?;
    Ok((split_snapshot, source_target_oid, source_suffix))
}

fn ensure_source_record_budget(
    inputs: &VerifyInputs,
    oid: &str,
    bytes: usize,
) -> Result<(), VerifyError> {
    if inputs.records.iter().any(|record| record.oid == oid) {
        return Ok(());
    }
    crate::resource::ensure_retained(inputs.retained_commit_bytes, bytes)
        .map_err(|message| VerifyError::Resources { message })
}

fn validate_reparent_counts(
    split_count: usize,
    suffix_count: usize,
    output_count: usize,
    findings: &mut Vec<Finding>,
) -> Result<(), VerifyError> {
    if split_count == 0 {
        findings.push(finding(
            "verify.reparent",
            Severity::Error,
            None,
            None,
            "captured reparent plan contains no split units".to_owned(),
        ));
    }
    if suffix_count == 0 {
        findings.push(finding(
            "verify.reparent",
            Severity::Error,
            None,
            None,
            "matching reparent receipt has an empty source suffix".to_owned(),
        ));
    }
    let expected_count = split_count
        .checked_add(suffix_count)
        .ok_or_else(|| allocation_error("reparent commit count overflow"))?;
    if output_count != expected_count {
        findings.push(finding(
            "verify.reparent",
            Severity::Error,
            None,
            None,
            format!(
                "reparent output contains {output_count} commits; captured plan expects {expected_count}"
            ),
        ));
    }
    Ok(())
}

fn reparent_report(
    inputs: VerifyInputs,
    findings: Vec<Finding>,
    audit: ReparentAudit,
) -> VerifyReport {
    let assigned = audit
        .source_path_set
        .iter()
        .filter(|path| {
            audit
                .prefix_changes
                .get(*path)
                .is_some_and(|changes| !changes.is_empty())
        })
        .count();
    VerifyReport {
        gate: None,
        findings,
        summary: Summary {
            units: inputs.records.len(),
            paths: audit.source_path_set.len(),
            assigned,
        },
        base: inputs.base.oid,
        head: inputs.head_oid,
        against: inputs.against_oid,
        tree: inputs.head_tree,
        commits: audit.audited.verified_commits,
        matches: false,
    }
}

fn audit_reparent_outputs<B: VcsBackend>(
    backend: &B,
    inputs: &VerifyInputs,
    split_snapshot: &gitmonger_vcs::Snapshot,
    split_count: usize,
    source_suffix: &SourceSuffix,
    options: &VerifyOptions,
    findings: &mut Vec<Finding>,
) -> Result<ReparentAudit, VerifyError> {
    let source_paths = source_changes(split_snapshot.changes.clone());
    let source_path_set = source_paths.keys().cloned().collect::<BTreeSet<_>>();
    let audited = audit_records(
        backend,
        &inputs.records,
        &source_path_set,
        options.require_good_signature,
        options.allow_unsigned,
        Some(split_count),
        findings,
    )?;
    let prefix_per_commit = audited.per_commit_changes.get(..split_count).unwrap_or(&[]);
    let mut retained = RetainedEvidenceBudget {
        bytes: audited.evidence_bytes,
    };
    append_unknown_output_findings(findings, &source_path_set, prefix_per_commit, &mut retained)?;
    let prefix_changes =
        prefix_output_changes(&audited.output_changes, split_count, retained.bytes)?;
    audit_coverage(backend, &source_paths, &prefix_changes, findings)?;
    if inputs.head_tree != inputs.against_tree {
        findings.push(finding(
            "verify.tree_mismatch",
            Severity::Error,
            None,
            None,
            format!(
                "range head tree {} does not match against tree {}",
                inputs.head_tree, inputs.against_tree
            ),
        ));
    }
    match inputs
        .records
        .get(split_count.checked_sub(1).unwrap_or(usize::MAX))
    {
        Some(split) if split.tree != split_snapshot.target_tree => findings.push(finding(
            "verify.reparent",
            Severity::Error,
            None,
            None,
            format!(
                "split-prefix tree {} differs from captured target tree {}",
                split.tree, split_snapshot.target_tree
            ),
        )),
        None if split_count != 0 => findings.push(finding(
            "verify.reparent",
            Severity::Error,
            None,
            None,
            "reparent output has no split-prefix head".to_owned(),
        )),
        _ => {}
    }
    compare_reparent_suffix(
        backend,
        &source_suffix.oids,
        inputs.records.get(split_count..).unwrap_or(&[]),
        inputs
            .records
            .get(split_count.checked_sub(1).unwrap_or(usize::MAX)),
        findings,
    )?;
    Ok(ReparentAudit {
        audited,
        source_path_set,
        prefix_changes,
    })
}

fn append_reparent_plan_findings<B: VcsBackend>(
    backend: &B,
    context: &ReparentPlanContext<'_>,
    receipt_error: Option<String>,
    findings: &mut Vec<Finding>,
) {
    let mut drift = Vec::new();
    match crate::hunks::Catalog::read_for_plan(backend, context.split_snapshot, context.plan) {
        Ok(catalog) => compare_plan(
            backend,
            context.plan,
            (&context.source_target.oid, &context.inputs.base),
            context
                .inputs
                .records
                .get(..context.split_count)
                .unwrap_or(&[]),
            context.prefix_per_commit,
            Some(&catalog),
            &mut drift,
        ),
        Err(error) => findings.push(finding(
            "verify.reparent",
            Severity::Error,
            None,
            None,
            format!("split-prefix hunk catalog is unreadable: {error}"),
        )),
    }
    if let Some(error) = receipt_error {
        drift.push(error);
    }
    if !drift.is_empty() {
        append_plan_drift(findings, drift);
    }
}

struct ReparentAudit {
    audited: AuditedRecords,
    source_path_set: BTreeSet<String>,
    prefix_changes: BTreeMap<String, Vec<CommitPathChange>>,
}

struct ReparentPlanContext<'a> {
    plan: &'a Plan,
    split_snapshot: &'a gitmonger_vcs::Snapshot,
    source_target: &'a gitmonger_vcs::CommitRecord,
    inputs: &'a VerifyInputs,
    split_count: usize,
    prefix_per_commit: &'a [Vec<ChangedEntry>],
}

fn prefix_output_changes(
    changes: &BTreeMap<String, Vec<CommitPathChange>>,
    count: usize,
    initial_bytes: usize,
) -> Result<BTreeMap<String, Vec<CommitPathChange>>, VerifyError> {
    let mut retained = BTreeMap::new();
    let mut budget = RetainedEvidenceBudget {
        bytes: initial_bytes,
    };
    for (path, entries) in changes {
        let mut prefix = Vec::new();
        for entry in entries.iter().filter(|entry| entry.commit <= count) {
            let entry_bytes = commit_path_change_evidence_bytes(entry)?;
            budget.retain(
                path.len()
                    .checked_add(TREE_EVIDENCE_OVERHEAD)
                    .and_then(|bytes| bytes.checked_add(entry_bytes))
                    .ok_or_else(|| allocation_error("reparent path accounting overflowed"))?,
                "reparent path changes",
            )?;
            prefix
                .try_reserve(1)
                .map_err(|error| allocation_error(&format!("reparent path changes: {error}")))?;
            prefix.push(entry.clone());
        }
        if !prefix.is_empty() {
            retained.insert(path.clone(), prefix);
        }
    }
    Ok(retained)
}

fn reparent_source_suffix<B: VcsBackend>(
    backend: &B,
    target: &str,
    head: &str,
    retained_commit_bytes: usize,
    output_oids: &HashSet<&str>,
) -> Result<SourceSuffix, VerifyError> {
    let mut current = backend.read_commit(head).map_err(VerifyError::Backend)?;
    let mut reverse = Vec::new();
    let mut seen = HashSet::new();
    let mut source_bytes = 0usize;
    while current.oid != target {
        if reverse.len() >= MAX_DESCENDANT_COMMITS {
            return Err(VerifyError::Resources {
                message: format!(
                    "source descendant suffix exceeds {MAX_DESCENDANT_COMMITS}-commit limit"
                ),
            });
        }
        seen.try_reserve(1)
            .map_err(|error| allocation_error(&format!("verification traversal set: {error}")))?;
        if !seen.insert(current.oid.clone()) {
            return Err(VerifyError::NonLinearRange {
                range: format!("{target}..{head}"),
                message: "source descendant suffix repeats a commit".to_owned(),
            });
        }
        if current.parents.len() != 1 {
            return Err(VerifyError::NonLinearRange {
                range: format!("{target}..{head}"),
                message: format!("source descendant {} is not single-parent", current.oid),
            });
        }
        let bytes = validate_commit_record(&current)?;
        crate::resource::add_retained(&mut source_bytes, bytes)
            .map_err(|message| VerifyError::Resources { message })?;
        if !output_oids.contains(current.oid.as_str()) {
            crate::resource::ensure_retained(retained_commit_bytes, bytes)
                .map_err(|message| VerifyError::Resources { message })?;
        }
        let parent = current
            .parents
            .first()
            .ok_or_else(|| allocation_error("source descendant parent disappeared"))?
            .clone();
        reverse
            .try_reserve(1)
            .map_err(|error| allocation_error(&format!("source descendant records: {error}")))?;
        reverse.push(current.oid.clone());
        drop(current);
        current = backend.read_commit(&parent).map_err(VerifyError::Backend)?;
    }
    reverse.reverse();
    Ok(SourceSuffix { oids: reverse })
}

fn discover_reparent_receipt<B: VcsBackend>(
    backend: &B,
    against_oid: &str,
    output_head: &str,
    expected_base: &str,
    retained_commit_bytes: usize,
) -> Result<Option<ReparentReceipt>, VerifyError> {
    let refs =
        crate::resource::gitmonger_refs(backend, REPARENT_PREFIX).map_err(VerifyError::Backend)?;
    for reference in refs {
        let Some(tail) = reference.name.strip_prefix(REPARENT_PREFIX) else {
            continue;
        };
        let Some((branch, slot)) = tail.rsplit_once('/') else {
            continue;
        };
        if branch.is_empty() || slot.is_empty() {
            continue;
        }
        let run_ref = format!("refs/gitmonger/run/{branch}/{slot}");
        if backend
            .ref_value(&run_ref)
            .map_err(VerifyError::Backend)?
            .as_deref()
            != Some(output_head)
        {
            continue;
        }
        let commit = match backend.read_commit(&reference.oid) {
            Ok(commit) => commit,
            Err(error) => {
                return Ok(Some(ReparentReceipt {
                    plan: None,
                    error: Some(format!(
                        "matching reparent receipt {} is unreadable: {error}",
                        reference.name
                    )),
                }));
            }
        };
        let bytes = validate_commit_record(&commit)?;
        crate::resource::ensure_retained(retained_commit_bytes, bytes)
            .map_err(|message| VerifyError::Resources { message })?;
        if commit.parents.len() != 1
            || commit.parents.first().map(String::as_str) != Some(against_oid)
        {
            return Ok(Some(ReparentReceipt {
                plan: None,
                error: Some(format!(
                    "matching reparent receipt {} has an unexpected parent",
                    reference.name
                )),
            }));
        }
        match read_plan_from_receipt(backend, &commit) {
            Ok(plan) => {
                let base_matches = backend
                    .inspect(&plan.meta.target, &plan.meta.base)
                    .is_ok_and(|snapshot| snapshot.base == expected_base);
                if !base_matches {
                    return Ok(Some(ReparentReceipt {
                        plan: None,
                        error: Some(format!(
                            "matching reparent receipt {} resolves to a different base",
                            reference.name
                        )),
                    }));
                }
                return Ok(Some(ReparentReceipt {
                    plan: Some(plan),
                    error: None,
                }));
            }
            Err(error) => {
                return Ok(Some(ReparentReceipt {
                    plan: None,
                    error: Some(error),
                }));
            }
        }
    }
    Ok(None)
}

fn read_plan_from_receipt<B: VcsBackend>(
    backend: &B,
    receipt: &gitmonger_vcs::CommitRecord,
) -> Result<Plan, String> {
    let entries = backend
        .read_tree_bounded(&receipt.tree, MAX_TREE_OBJECT_BYTES)
        .map_err(|error| format!("receipt tree is unreadable: {error}"))?;
    if entries.len() != 1 {
        return Err("receipt tree must contain exactly one entry".to_owned());
    }
    let Some((path, entry)) = entries.first() else {
        return Err("receipt tree has no plan.toml entry".to_owned());
    };
    if path != "plan.toml" || entry.mode != 0o100_644 {
        return Err("receipt tree must contain exactly one regular plan.toml".to_owned());
    }
    let bytes = backend
        .read_blob_bounded(&entry.oid, MAX_PROVENANCE_PLAN_BYTES)
        .map_err(|error| format!("receipt plan.toml is unreadable: {error}"))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|error| format!("receipt plan.toml is not UTF-8: {error}"))?;
    model::parse(text, PlanFormat::Toml)
        .map_err(|error| format!("receipt plan.toml is invalid: {error}"))
}

fn compare_reparent_suffix<B: VcsBackend>(
    backend: &B,
    source_oids: &[String],
    rewritten: &[gitmonger_vcs::CommitRecord],
    split: Option<&gitmonger_vcs::CommitRecord>,
    findings: &mut Vec<Finding>,
) -> Result<(), VerifyError> {
    let Some(split) = split else {
        findings.push(finding(
            "verify.reparent",
            Severity::Error,
            None,
            None,
            "reparent output has no split-prefix head".to_owned(),
        ));
        return Ok(());
    };
    if source_oids.len() != rewritten.len() {
        findings.push(finding(
            "verify.reparent",
            Severity::Error,
            None,
            None,
            "rewritten descendant suffix length differs from source suffix".to_owned(),
        ));
        return Ok(());
    }
    let mut parent = split.oid.clone();
    for (index, (source_oid, rewritten)) in source_oids.iter().zip(rewritten).enumerate() {
        let source = backend
            .read_commit(source_oid)
            .map_err(VerifyError::Backend)?;
        validate_commit_record(&source)?;
        let Some(expected_parent) = rewritten.parents.first() else {
            findings.push(finding(
                "verify.reparent",
                Severity::Error,
                None,
                None,
                format!("rewritten descendant {} has no parent", rewritten.oid),
            ));
            continue;
        };
        if rewritten.parents.len() != 1 || expected_parent != &parent {
            findings.push(finding(
                "verify.reparent",
                Severity::Error,
                None,
                None,
                format!(
                    "rewritten descendant {} has an unexpected parent",
                    rewritten.oid
                ),
            ));
        }
        if rewritten.tree != source.tree
            || rewritten.message != source.message
            || rewritten.author != source.author
            || rewritten.committer != source.committer
            || !same_non_signature_headers(&rewritten.extra_headers, &source.extra_headers)
        {
            findings.push(finding(
                "verify.reparent",
                Severity::Error,
                None,
                None,
                format!(
                    "rewritten descendant {} does not preserve source metadata {} at position {}",
                    rewritten.oid,
                    source.oid,
                    index + 1
                ),
            ));
        }
        parent.clone_from(&rewritten.oid);
    }
    Ok(())
}

fn run_gate<B: VcsBackend>(
    backend: &mut B,
    report: &mut VerifyReport,
    options: &crate::GateOptions,
) -> Result<(), VerifyError> {
    // The caller owns this lock for the complete checkout, execution, and
    // restoration sequence.  The session coordinator assumes it is held.
    let _lock = backend
        .acquire_operation_lock()
        .map_err(VerifyError::Backend)?;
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
    let descendant_start =
        discover_reparent_receipt(backend, &target.oid, &report.head, &report.base, 0)
            .ok()
            .flatten()
            .and_then(|receipt| receipt.plan)
            .map(|plan| plan.units.len());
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
        let changes = commit_changes(backend, &record, 0)?;
        commits.push(crate::gate::session::GateCommit {
            stage: descendant_start.filter(|start| index >= *start).map_or(
                crate::GateStage::Unit { unit },
                |start| crate::GateStage::Descendant {
                    descendant: index.saturating_sub(start).saturating_add(1),
                },
            ),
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
    head_oid: String,
    head_tree: String,
    against_oid: String,
    against_tree: String,
    records: Vec<gitmonger_vcs::CommitRecord>,
    retained_commit_bytes: usize,
    snapshot: gitmonger_vcs::Snapshot,
}

struct BoundedRecords {
    records: Vec<gitmonger_vcs::CommitRecord>,
    retained_commit_bytes: usize,
}

struct SourceSuffix {
    oids: Vec<String>,
}

struct ReparentReceipt {
    plan: Option<Plan>,
    error: Option<String>,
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
    let base_bytes = validate_commit_record(&base)?;
    let head = backend
        .read_commit(head_ref)
        .map_err(VerifyError::Backend)?;
    validate_commit_record(&head)?;
    let head_oid = head.oid.clone();
    let head_tree = head.tree.clone();
    if base.oid == head.oid {
        return Err(VerifyError::InvalidRange {
            range: range.to_owned(),
            message: "range must contain at least one commit".to_owned(),
        });
    }
    let (against_oid, against_tree) = {
        let against = backend.read_commit(against).map_err(VerifyError::Backend)?;
        validate_commit_record(&against)?;
        (against.oid.clone(), against.tree.clone())
    };
    let base_oid = base.oid.clone();
    let mut retained_commit_bytes = 0usize;
    add_retained_commit_bytes(&mut retained_commit_bytes, base_bytes)?;
    let bounded = linear_range(
        backend,
        range,
        base_oid.as_str(),
        head,
        retained_commit_bytes,
    )?;
    let snapshot = backend
        .inspect(&against_oid, &base_oid)
        .map_err(VerifyError::Backend)?;
    Ok(VerifyInputs {
        base,
        head_oid,
        head_tree,
        against_oid,
        against_tree,
        records: bounded.records,
        retained_commit_bytes: bounded.retained_commit_bytes,
        snapshot,
    })
}

struct AuditedRecords {
    verified_commits: Vec<VerifiedCommit>,
    output_changes: BTreeMap<String, Vec<CommitPathChange>>,
    per_commit_changes: Vec<Vec<ChangedEntry>>,
    evidence_bytes: usize,
}

fn changed_entry_evidence_bytes(change: &ChangedEntry) -> Result<usize, VerifyError> {
    path_entry_evidence_bytes(&change.path, change.before.as_ref(), change.after.as_ref())
}

fn commit_path_change_evidence_bytes(change: &CommitPathChange) -> Result<usize, VerifyError> {
    path_entry_evidence_bytes("", change.before.as_ref(), change.after.as_ref())
}

fn path_entry_evidence_bytes(
    path: &str,
    before: Option<&TreeEntry>,
    after: Option<&TreeEntry>,
) -> Result<usize, VerifyError> {
    let mut bytes = path
        .len()
        .checked_add(TREE_EVIDENCE_OVERHEAD)
        .ok_or_else(|| allocation_error("tree path accounting overflowed"))?;
    for entry in [before, after].into_iter().flatten() {
        bytes = bytes
            .checked_add(entry.oid.len())
            .and_then(|bytes| bytes.checked_add(TREE_EVIDENCE_OVERHEAD))
            .ok_or_else(|| allocation_error("tree entry accounting overflowed"))?;
    }
    Ok(bytes)
}

fn audit_records<B: VcsBackend>(
    backend: &B,
    records: &[gitmonger_vcs::CommitRecord],
    source_paths: &BTreeSet<String>,
    require_good_signature: bool,
    allow_unsigned: bool,
    descendant_start: Option<usize>,
    findings: &mut Vec<Finding>,
) -> Result<AuditedRecords, VerifyError> {
    let mut output_changes = BTreeMap::<String, Vec<CommitPathChange>>::new();
    let mut per_commit_changes = Vec::new();
    let mut verified_commits = Vec::new();
    let mut evidence = RetainedEvidenceBudget::default();
    findings
        .try_reserve(records.len())
        .map_err(|error| allocation_error(&format!("verification findings: {error}")))?;
    for (commit_index, record) in records.iter().enumerate() {
        let signature = backend
            .signature_state(&record.oid)
            .map_err(VerifyError::Backend)?;
        evidence.retain(
            record
                .oid
                .len()
                .checked_add(TREE_EVIDENCE_OVERHEAD)
                .ok_or_else(|| allocation_error("verified commit accounting overflowed"))?,
            "commit evidence",
        )?;
        verified_commits
            .try_reserve(1)
            .map_err(|error| allocation_error(&format!("verified commits: {error}")))?;
        verified_commits.push(VerifiedCommit {
            oid: record.oid.clone(),
            signature,
        });
        let position = commit_index
            .checked_add(1)
            .ok_or_else(|| allocation_error("verification commit index overflow"))?;
        let (unit, label) = if let Some(start) = descendant_start
            && let Some(descendant) = commit_index.checked_sub(start)
        {
            let descendant = descendant
                .checked_add(1)
                .ok_or_else(|| allocation_error("verification descendant index overflow"))?;
            (None, format!("descendant {descendant}"))
        } else {
            (Some(position), "commit".to_owned())
        };
        append_signature_finding(
            findings,
            unit,
            &label,
            &record.oid,
            signature,
            require_good_signature,
            allow_unsigned,
        );
        let changes = commit_changes(backend, record, evidence.bytes)?;
        for change in &changes {
            evidence.retain(changed_entry_evidence_bytes(change)?, "path changes")?;
            if source_paths.contains(&change.path) {
                evidence.retain(changed_entry_evidence_bytes(change)?, "path audit")?;
                let retained = output_changes.entry(change.path.clone()).or_default();
                retained
                    .try_reserve(1)
                    .map_err(|error| allocation_error(&format!("path audit changes: {error}")))?;
                retained.push(CommitPathChange {
                    commit: commit_index + 1,
                    before: change.before.clone(),
                    after: change.after.clone(),
                });
            }
        }
        per_commit_changes
            .try_reserve(1)
            .map_err(|error| allocation_error(&format!("per-commit changes: {error}")))?;
        per_commit_changes.push(changes);
    }
    Ok(AuditedRecords {
        verified_commits,
        output_changes,
        per_commit_changes,
        evidence_bytes: evidence.bytes,
    })
}

fn parse_range(range: &str) -> Result<(&str, &str), VerifyError> {
    match range_syntax(range) {
        RangeSyntax::TwoDot { base, head } => Ok((base, head)),
        RangeSyntax::Revision => Err(invalid_range(range, "expected exactly one separator")),
        RangeSyntax::Malformed => Err(invalid_range(
            range,
            "expected non-empty base and head with exactly one separator",
        )),
    }
}

fn invalid_range(range: &str, message: &str) -> VerifyError {
    VerifyError::InvalidRange {
        range: range.to_owned(),
        message: message.to_owned(),
    }
}

fn validate_commit_record(record: &gitmonger_vcs::CommitRecord) -> Result<usize, VerifyError> {
    crate::resource::record_bytes(record).map_err(|message| VerifyError::Resources { message })
}

fn account_commit_record(
    record: &gitmonger_vcs::CommitRecord,
    retained_bytes: &mut usize,
) -> Result<(), VerifyError> {
    let bytes = validate_commit_record(record)?;
    add_retained_commit_bytes(retained_bytes, bytes)
}

fn add_retained_commit_bytes(retained_bytes: &mut usize, bytes: usize) -> Result<(), VerifyError> {
    crate::resource::add_retained(retained_bytes, bytes)
        .map_err(|message| VerifyError::Resources { message })
}

fn linear_range<B: VcsBackend>(
    backend: &B,
    range: &str,
    base_oid: &str,
    head_record: gitmonger_vcs::CommitRecord,
    mut retained_commit_bytes: usize,
) -> Result<BoundedRecords, VerifyError> {
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    let mut current = head_record;
    loop {
        if current.oid == base_oid {
            break;
        }
        if records.len() >= MAX_OUTPUT_COMMITS {
            return Err(VerifyError::Resources {
                message: format!(
                    "verification output exceeds {MAX_OUTPUT_COMMITS} commits ({MAX_SPLIT_COMMITS} split units plus {MAX_DESCENDANT_COMMITS} descendants)"
                ),
            });
        }
        seen.try_reserve(1)
            .map_err(|error| allocation_error(&format!("verification traversal set: {error}")))?;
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
        account_commit_record(&current, &mut retained_commit_bytes)?;
        records
            .try_reserve(1)
            .map_err(|error| allocation_error(&format!("verification commit records: {error}")))?;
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
    Ok(BoundedRecords {
        records,
        retained_commit_bytes,
    })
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
    retained_bytes: usize,
) -> Result<Vec<ChangedEntry>, VerifyError> {
    let parent = record
        .parents
        .first()
        .ok_or_else(|| VerifyError::NonLinearRange {
            range: record.oid.clone(),
            message: "range commit has no parent".to_owned(),
        })?;
    let parent_record = backend.read_commit(parent).map_err(VerifyError::Backend)?;
    if parent_record.tree == record.tree {
        return Ok(Vec::new());
    }
    let parent_tree = parent_record.tree.clone();
    drop(parent_record);
    let mut budget = TreeTraversalBudget::default();
    let before = flatten_tree(backend, &parent_tree, &mut budget, retained_bytes)?;
    let after = flatten_tree(backend, &record.tree, &mut budget, retained_bytes)?;
    tree_changes(&before, &after, &mut budget, retained_bytes)
}

#[derive(Default)]
struct TreeTraversalBudget {
    entry_visits: usize,
    bytes: usize,
}

impl TreeTraversalBudget {
    fn ensure_available(&self, retained_bytes: usize) -> Result<(), VerifyError> {
        if self.entry_visits >= MAX_TREE_ENTRY_VISITS {
            return Err(VerifyError::Resources {
                message: format!(
                    "verification tree traversal exceeds {MAX_TREE_ENTRY_VISITS} entry visits"
                ),
            });
        }
        if self.bytes >= MAX_TREE_EVIDENCE_BYTES
            || retained_bytes
                .checked_add(self.bytes)
                .is_none_or(|bytes| bytes >= MAX_TREE_EVIDENCE_BYTES)
        {
            return Err(VerifyError::Resources {
                message: format!(
                    "verification temporary tree evidence exceeds {MAX_TREE_EVIDENCE_BYTES} bytes"
                ),
            });
        }
        Ok(())
    }

    fn visit(&mut self, retained_bytes: usize) -> Result<(), VerifyError> {
        self.ensure_available(retained_bytes)?;
        self.entry_visits = self
            .entry_visits
            .checked_add(1)
            .ok_or_else(|| allocation_error("tree entry visit count overflowed"))?;
        if self.entry_visits > MAX_TREE_ENTRY_VISITS {
            return Err(VerifyError::Resources {
                message: format!(
                    "verification tree traversal exceeds {MAX_TREE_ENTRY_VISITS} entry visits"
                ),
            });
        }
        Ok(())
    }

    fn retain(
        &mut self,
        bytes: usize,
        retained_bytes: usize,
        label: &str,
    ) -> Result<(), VerifyError> {
        let total = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| allocation_error("tree evidence byte count overflowed"))?;
        if total > MAX_TREE_EVIDENCE_BYTES
            || retained_bytes
                .checked_add(total)
                .is_none_or(|total| total > MAX_TREE_EVIDENCE_BYTES)
        {
            return Err(VerifyError::Resources {
                message: format!(
                    "verification temporary {label} plus retained evidence exceeds {MAX_TREE_EVIDENCE_BYTES} bytes"
                ),
            });
        }
        self.bytes = total;
        Ok(())
    }
}

#[derive(Default)]
struct RetainedEvidenceBudget {
    bytes: usize,
}

impl RetainedEvidenceBudget {
    fn retain(&mut self, bytes: usize, label: &str) -> Result<(), VerifyError> {
        let total = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| allocation_error("retained tree evidence byte count overflowed"))?;
        if total > MAX_TREE_EVIDENCE_BYTES {
            return Err(VerifyError::Resources {
                message: format!(
                    "verification retained {label} exceeds {MAX_TREE_EVIDENCE_BYTES} bytes"
                ),
            });
        }
        self.bytes = total;
        Ok(())
    }
}

enum TreeWork {
    Enter { prefix: String, tree: String },
    Exit(String),
}

fn flatten_tree<B: VcsBackend>(
    backend: &B,
    root: &str,
    budget: &mut TreeTraversalBudget,
    retained_bytes: usize,
) -> Result<BTreeMap<String, TreeEntry>, VerifyError> {
    let mut entries = BTreeMap::new();
    let mut pending = Vec::new();
    pending
        .try_reserve(1)
        .map_err(|error| allocation_error(&format!("tree traversal stack: {error}")))?;
    pending.push(TreeWork::Enter {
        prefix: String::new(),
        tree: root.to_owned(),
    });
    let mut ancestors = HashSet::new();
    while let Some(work) = pending.pop() {
        let (prefix, tree) = match work {
            TreeWork::Enter { prefix, tree } => (prefix, tree),
            TreeWork::Exit(tree) => {
                ancestors.remove(&tree);
                continue;
            }
        };
        budget.ensure_available(retained_bytes)?;
        ancestors
            .try_reserve(1)
            .map_err(|error| allocation_error(&format!("tree ancestor set: {error}")))?;
        if !ancestors.insert(tree.clone()) {
            return Err(VerifyError::InvalidTree {
                tree,
                message: "tree graph contains a cycle along one path".to_owned(),
            });
        }
        let children = backend
            .read_tree_bounded(&tree, MAX_TREE_OBJECT_BYTES)
            .map_err(VerifyError::Backend)?;
        pending
            .try_reserve(1)
            .map_err(|error| allocation_error(&format!("tree traversal stack: {error}")))?;
        pending.push(TreeWork::Exit(tree.clone()));
        for (name, entry) in children {
            budget.visit(retained_bytes)?;
            let child_bytes = name
                .len()
                .checked_add(entry.oid.len())
                .and_then(|bytes| bytes.checked_add(TREE_EVIDENCE_OVERHEAD))
                .ok_or_else(|| allocation_error("tree entry accounting overflowed"))?;
            budget.retain(child_bytes, retained_bytes, "tree evidence")?;
            if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                return Err(VerifyError::InvalidTree {
                    tree: tree.clone(),
                    message: format!("tree entry name {name} is not an immediate name"),
                });
            }
            let path = join_tree_path(&prefix, &name, &tree)?;
            budget.retain(
                path.len()
                    .checked_add(TREE_EVIDENCE_OVERHEAD)
                    .ok_or_else(|| allocation_error("tree path accounting overflowed"))?,
                retained_bytes,
                "tree paths",
            )?;
            if is_tree_mode(entry.mode) {
                pending
                    .try_reserve(1)
                    .map_err(|error| allocation_error(&format!("tree traversal stack: {error}")))?;
                pending.push(TreeWork::Enter {
                    prefix: path,
                    tree: entry.oid,
                });
            } else if entries.insert(path.clone(), entry).is_some() {
                return Err(VerifyError::InvalidTree {
                    tree: tree.clone(),
                    message: format!("tree contains duplicate path {path}"),
                });
            }
        }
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
    budget: &mut TreeTraversalBudget,
    retained_bytes: usize,
) -> Result<Vec<ChangedEntry>, VerifyError> {
    let mut before = before.iter().peekable();
    let mut after = after.iter().peekable();
    let mut changes = Vec::new();
    loop {
        let next = match (before.peek(), after.peek()) {
            (None, None) => break,
            (Some((path, entry)), None) => (path.as_str(), Some(*entry), None),
            (None, Some((path, entry))) => (path.as_str(), None, Some(*entry)),
            (Some((before_path, before_entry)), Some((after_path, after_entry))) => {
                match before_path.cmp(after_path) {
                    std::cmp::Ordering::Less => (before_path.as_str(), Some(*before_entry), None),
                    std::cmp::Ordering::Greater => (after_path.as_str(), None, Some(*after_entry)),
                    std::cmp::Ordering::Equal => (
                        before_path.as_str(),
                        Some(*before_entry),
                        Some(*after_entry),
                    ),
                }
            }
        };
        match (before.peek(), after.peek()) {
            (Some((before_path, _)), Some((after_path, _))) if before_path == after_path => {
                before.next();
                after.next();
            }
            (Some((before_path, _)), _) if before_path.as_str() == next.0 => {
                before.next();
            }
            (_, Some((after_path, _))) if after_path.as_str() == next.0 => {
                after.next();
            }
            _ => return Err(allocation_error("tree change merge lost its cursor")),
        }
        if next.1 != next.2 {
            append_tree_change(&mut changes, budget, retained_bytes, next.0, next.1, next.2)?;
        }
    }
    Ok(changes)
}

fn append_tree_change(
    changes: &mut Vec<ChangedEntry>,
    budget: &mut TreeTraversalBudget,
    retained_bytes: usize,
    path: &str,
    before: Option<&TreeEntry>,
    after: Option<&TreeEntry>,
) -> Result<(), VerifyError> {
    let mut bytes = path
        .len()
        .checked_add(TREE_EVIDENCE_OVERHEAD)
        .ok_or_else(|| allocation_error("tree change path accounting overflowed"))?;
    for entry in [before, after].into_iter().flatten() {
        bytes = bytes
            .checked_add(entry.oid.len())
            .and_then(|bytes| bytes.checked_add(TREE_EVIDENCE_OVERHEAD))
            .ok_or_else(|| allocation_error("tree change accounting overflowed"))?;
    }
    budget.retain(bytes, retained_bytes, "tree changes")?;
    changes
        .try_reserve(1)
        .map_err(|error| allocation_error(&format!("tree changes: {error}")))?;
    changes.push(ChangedEntry {
        path: path.to_owned(),
        before: before.cloned(),
        after: after.cloned(),
    });
    Ok(())
}

fn append_unknown_output_findings(
    findings: &mut Vec<Finding>,
    source_paths: &BTreeSet<String>,
    per_commit_changes: &[Vec<ChangedEntry>],
    retained: &mut RetainedEvidenceBudget,
) -> Result<(), VerifyError> {
    let mut unknown = BTreeSet::new();
    for changes in per_commit_changes {
        for change in changes {
            if !source_paths.contains(&change.path) {
                if unknown.contains(&change.path) {
                    continue;
                }
                retained.retain(
                    change
                        .path
                        .len()
                        .checked_add(TREE_EVIDENCE_OVERHEAD)
                        .ok_or_else(|| allocation_error("unknown path accounting overflowed"))?,
                    "unknown verification paths",
                )?;
                unknown.insert(change.path.clone());
            }
        }
    }
    for path in unknown {
        findings
            .try_reserve(1)
            .map_err(|error| allocation_error(&format!("unknown path findings: {error}")))?;
        findings.push(finding(
            "coverage.unknown",
            Severity::Error,
            Some(path.clone()),
            None,
            format!("output history changes path {path} absent from net base..against diff"),
        ));
    }
    Ok(())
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

        let base_bytes = read_entry_bytes(
            backend,
            source.before.as_ref(),
            MAX_REPEATED_TEXT_BLOB_BYTES,
        )?;
        let target_bytes =
            read_entry_bytes(backend, source.after.as_ref(), MAX_REPEATED_TEXT_BLOB_BYTES)?;
        // A hunk subset can add target content before removing base content.
        // Bound intermediate reads by both endpoints, not either one alone.
        let intermediate_limit = base_bytes
            .len()
            .checked_add(target_bytes.len())
            .ok_or_else(|| allocation_error("combined endpoint blob length overflow"))?;
        let audit = audit_repeated_text(
            backend,
            &base_bytes,
            &target_bytes,
            changes,
            intermediate_limit,
        )?;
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
    limit: usize,
) -> Result<Vec<u8>, VerifyError> {
    let Some(entry) = entry else {
        return Ok(Vec::new());
    };
    backend
        .read_blob_bounded(&entry.oid, limit)
        .map_err(VerifyError::Backend)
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
    target_bytes: &[u8],
    changes: &[CommitPathChange],
    intermediate_limit: usize,
) -> Result<RepeatedAudit, VerifyError> {
    let base_line_count = gitmonger_vcs::line_count(base_bytes);
    let mut scripts = Vec::new();
    scripts
        .try_reserve(changes.len())
        .map_err(|error| allocation_error(&format!("stable hunk scripts: {error}")))?;
    for change in changes {
        let before = read_entry_bytes(backend, change.before.as_ref(), intermediate_limit)?;
        let after = read_entry_bytes(backend, change.after.as_ref(), intermediate_limit)?;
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
    let mut audit = audit_stable_scripts(base_line_count, &scripts)?;
    // Scripts omit commits that do not touch this path. Translate their local
    // ordinal before exposing it as a unit in the complete output range.
    audit.commit = audit
        .commit
        .and_then(|position| position.checked_sub(1))
        .and_then(|index| changes.get(index))
        .map(|change| change.commit);
    drop(scripts);
    if audit.overlap
        && canonical_hunk_series(
            backend,
            base_bytes,
            target_bytes,
            changes,
            intermediate_limit,
        )?
    {
        return Ok(RepeatedAudit {
            overlap: false,
            commit: None,
        });
    }
    Ok(audit)
}

fn canonical_hunk_series<B: VcsBackend>(
    backend: &B,
    base_bytes: &[u8],
    target_bytes: &[u8],
    changes: &[CommitPathChange],
    intermediate_limit: usize,
) -> Result<bool, VerifyError> {
    let Some(mut proof) = repeated_text::CanonicalAudit::new(base_bytes, target_bytes)? else {
        return Ok(false);
    };
    for change in changes {
        let after = read_entry_bytes(backend, change.after.as_ref(), intermediate_limit)?;
        if !proof.advance(&after)? {
            return Ok(false);
        }
    }
    Ok(proof.complete())
}

/// Refuse span storage beyond [`MAX_REPEATED_TEXT_PROOF_BYTES`]. The counts
/// are the [`StableSpan`]s alive at once while one script is applied: the
/// current line labels, their replacement, the prior hunk spans and the
/// current hunk spans, counted twice because they are copied into the prior
/// list while still held.
fn ensure_stable_span_budget(
    labels: usize,
    replacement: usize,
    prior_hunks: usize,
    current_hunks: usize,
) -> Result<(), VerifyError> {
    let bytes = [
        labels,
        replacement,
        prior_hunks,
        current_hunks,
        current_hunks,
    ]
    .into_iter()
    .try_fold(0usize, usize::checked_add)
    .and_then(|spans| spans.checked_mul(std::mem::size_of::<StableSpan>()));
    match bytes {
        Some(bytes) if bytes <= MAX_REPEATED_TEXT_PROOF_BYTES => Ok(()),
        _ => Err(VerifyError::Resources {
            message: format!(
                "stable line spans exceed the {MAX_REPEATED_TEXT_PROOF_BYTES}-byte repeated-text proof budget"
            ),
        }),
    }
}

fn audit_stable_scripts(
    base_line_count: usize,
    scripts: &[Vec<TextEdit>],
) -> Result<RepeatedAudit, VerifyError> {
    ensure_stable_span_budget(base_line_count, 0, 0, 0)?;
    let mut labels = Vec::new();
    labels.try_reserve_exact(base_line_count).map_err(|error| {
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
        ensure_stable_span_budget(
            labels.len(),
            replacement_capacity,
            prior_hunks.len(),
            edits.len(),
        )?;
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
    unit: Option<usize>,
    label: &str,
    oid: &str,
    status: char,
    strict: bool,
    allow_unsigned: bool,
) {
    let disposition = classify_verify_signature(status, strict, allow_unsigned);
    let (severity, detail) = match disposition {
        SignatureDisposition::Good => return,
        SignatureDisposition::Warning => (
            Severity::Warn,
            if status == 'N' {
                "commit is unsigned; accepted by --allow-unsigned"
            } else {
                "signature is present but Git cannot establish good validity"
            },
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
        unit,
        format!("{label} {oid} reports signature status {status}: {detail}"),
    ));
}

fn audit_provenance<B: VcsBackend>(
    backend: &B,
    against_oid: &str,
    base: &gitmonger_vcs::CommitRecord,
    records: &[gitmonger_vcs::CommitRecord],
    per_commit_changes: &[Vec<ChangedEntry>],
    findings: &mut Vec<Finding>,
    retained_commit_bytes: usize,
) -> Result<(), VerifyError> {
    let ref_name = format!("refs/gitmonger/plans/{against_oid}");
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
    let entries = match backend.read_tree_bounded(&plan_commit.tree, MAX_TREE_OBJECT_BYTES) {
        Ok(entries) => entries,
        Err(error) => {
            drift.push(format!("provenance tree is unreadable: {error}"));
            append_plan_drift(findings, drift);
            return Ok(());
        }
    };
    ensure_provenance_target(backend, against_oid, records, retained_commit_bytes)?;
    audit_provenance_chain(
        backend,
        plan_commit,
        against_oid,
        retained_commit_bytes,
        &mut drift,
    )?;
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
    let bytes = match backend.read_blob_bounded(&plan_entry.oid, MAX_PROVENANCE_PLAN_BYTES) {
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
        Ok(snapshot) => match crate::hunks::Catalog::read_for_plan(backend, &snapshot, &plan) {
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
        (against_oid, base),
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

fn ensure_provenance_target<B: VcsBackend>(
    backend: &B,
    against_oid: &str,
    records: &[gitmonger_vcs::CommitRecord],
    retained_commit_bytes: usize,
) -> Result<(), VerifyError> {
    if records.iter().any(|record| record.oid == against_oid) {
        return Ok(());
    }
    let target = backend
        .read_commit(against_oid)
        .map_err(VerifyError::Backend)?;
    let bytes = validate_commit_record(&target)?;
    crate::resource::ensure_retained(retained_commit_bytes, bytes)
        .map_err(|message| VerifyError::Resources { message })
}

fn audit_provenance_chain<B: VcsBackend>(
    backend: &B,
    mut current: gitmonger_vcs::CommitRecord,
    target: &str,
    retained_commit_bytes: usize,
    drift: &mut Vec<String>,
) -> Result<(), VerifyError> {
    for _ in 0..4096 {
        let bytes = validate_commit_record(&current)?;
        crate::resource::ensure_retained(retained_commit_bytes, bytes)
            .map_err(|message| VerifyError::Resources { message })?;
        if current.parents.len() != 1 {
            let detail = if current.parents.is_empty() {
                format!("provenance commit {} has no parent", current.oid)
            } else {
                format!(
                    "provenance commit {} has {} parents",
                    current.oid,
                    current.parents.len()
                )
            };
            drift.push(format!(
                "{detail}; expected one parent ending at target {target}"
            ));
            return Ok(());
        }
        let Some(parent) = current.parents.first().cloned() else {
            drift.push(format!(
                "provenance commit {} has no readable parent; expected one parent ending at target {target}",
                current.oid
            ));
            return Ok(());
        };
        if parent == target {
            return Ok(());
        }
        drop(current);
        current = match backend.read_commit(&parent) {
            Ok(commit) => commit,
            Err(error) => {
                drift.push(format!(
                    "provenance parent {parent} is unreadable before target {target}: {error}"
                ));
                return Ok(());
            }
        };
    }
    drift.push(format!(
        "provenance parent chain exceeds safety bound before target {target}"
    ));
    Ok(())
}

fn compare_plan<B: VcsBackend>(
    backend: &B,
    plan: &Plan,
    range: (&str, &gitmonger_vcs::CommitRecord),
    records: &[gitmonger_vcs::CommitRecord],
    per_commit_changes: &[Vec<ChangedEntry>],
    catalog: Option<&crate::hunks::Catalog>,
    drift: &mut Vec<String>,
) {
    let (against_oid, base) = range;
    let target_matches = backend
        .inspect(&plan.meta.target, &plan.meta.base)
        .is_ok_and(|snapshot| snapshot.target == against_oid);
    if !target_matches {
        drift.push(format!(
            "plan target {} does not resolve to against commit {}",
            plan.meta.target, against_oid
        ));
    }
    let base_matches = backend
        .inspect(&plan.meta.target, &plan.meta.base)
        .is_ok_and(|snapshot| snapshot.base == base.oid);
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
        if !canonical_commit_message_matches(unit, &record.message) {
            drift.push(format!(
                "unit {} message or body differs from commit {}",
                index + 1,
                record.oid
            ));
        }
        let expected = unit
            .assigned_paths()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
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
            match backend.read_blob_bounded(&after.oid, expected.len()) {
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

fn canonical_commit_message_matches(unit: &crate::model::Unit, actual: &str) -> bool {
    let Some(rest) = actual.strip_prefix(&unit.message) else {
        return false;
    };
    let Some(body) = unit.body.as_deref() else {
        return if unit.message.ends_with('\n') {
            rest.is_empty()
        } else {
            rest == "\n"
        };
    };
    let Some(body_part) = rest.strip_prefix("\n\n") else {
        return false;
    };
    if body.is_empty() {
        return body_part.is_empty();
    }
    if body.ends_with('\n') {
        body_part == body
    } else {
        body_part.strip_suffix('\n') == Some(body)
    }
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

fn sort_findings(findings: &mut [Finding]) {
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
    use std::collections::{BTreeMap, HashMap};

    use super::{
        MAX_COMMIT_OBJECT_BYTES, MAX_OUTPUT_COMMITS, MAX_REPEATED_TEXT_PROOF_BYTES,
        MAX_TREE_ENTRY_VISITS, MAX_TREE_EVIDENCE_BYTES, RetainedEvidenceBudget,
        TreeTraversalBudget, VerifyOptions, VerifyReport, audit_stable_scripts,
        canonical_commit_message_matches, flatten_tree, linear_range, parse_range, tree_changes,
        validate_commit_record,
    };
    use crate::check::{Finding, Severity, Summary};
    use gitmonger_fixtures::GitRepository;
    use gitmonger_vcs::{
        BackendError, CommitRecord, CommitSpec, RefEdit, RefValue, RepoState, Signature, Storage,
        TextEdit, TreeEntry, VcsBackend, Writer,
    };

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

    fn test_commit(oid: &str, parent: Option<&str>) -> CommitRecord {
        CommitRecord {
            oid: oid.to_owned(),
            tree: "tree".to_owned(),
            parents: parent.into_iter().map(str::to_owned).collect(),
            author: Signature {
                name: "author".to_owned(),
                email: "author@example.invalid".to_owned(),
                seconds: 0,
                offset: 0,
            },
            committer: Signature {
                name: "committer".to_owned(),
                email: "committer@example.invalid".to_owned(),
                seconds: 0,
                offset: 0,
            },
            message: "message".to_owned(),
            extra_headers: Vec::new(),
        }
    }

    struct ChainBackend {
        commits: HashMap<String, CommitRecord>,
    }

    impl ChainBackend {
        fn unsupported<T>() -> Result<T, BackendError> {
            Err(BackendError::new(
                "repo.unsupported",
                "bounded linear-range test backend does not write repository state",
            ))
        }
    }

    impl VcsBackend for ChainBackend {
        fn inspect(
            &self,
            _target: &str,
            _base: &str,
        ) -> Result<gitmonger_vcs::Snapshot, BackendError> {
            Self::unsupported()
        }

        fn state(&self) -> Result<RepoState, BackendError> {
            Self::unsupported()
        }

        fn read_commit(&self, revision: &str) -> Result<CommitRecord, BackendError> {
            self.commits.get(revision).cloned().ok_or_else(|| {
                BackendError::unknown_object(revision, "test commit is not in the chain")
            })
        }

        fn tree_of(&self, _revision: &str) -> Result<String, BackendError> {
            Self::unsupported()
        }

        fn build_tree(
            &mut self,
            _base_tree: &str,
            _target_tree: &str,
            _paths: &[String],
        ) -> Result<String, BackendError> {
            Self::unsupported()
        }

        fn commit(&mut self, _spec: &CommitSpec) -> Result<String, BackendError> {
            Self::unsupported()
        }

        fn store_plan(
            &mut self,
            _parent: &str,
            _text: &str,
            _committer: &Signature,
        ) -> Result<String, BackendError> {
            Self::unsupported()
        }

        fn runner(&self) -> Result<Signature, BackendError> {
            Self::unsupported()
        }

        fn signing_default(&self) -> Result<bool, BackendError> {
            Self::unsupported()
        }

        fn signature_state(&self, _oid: &str) -> Result<char, BackendError> {
            Self::unsupported()
        }

        fn ref_value(&self, _name: &str) -> Result<Option<String>, BackendError> {
            Self::unsupported()
        }

        fn refs(&self, _prefix: &str) -> Result<Vec<RefValue>, BackendError> {
            Self::unsupported()
        }

        fn edit_refs(
            &mut self,
            _edits: &[RefEdit],
            _committer: &Signature,
        ) -> Result<(), BackendError> {
            Self::unsupported()
        }

        fn published(
            &self,
            _target: &str,
            _branch: &str,
        ) -> Result<gitmonger_vcs::Published, BackendError> {
            Self::unsupported()
        }

        fn read_blob(&self, _oid: &str) -> Result<Vec<u8>, BackendError> {
            Self::unsupported()
        }

        fn read_tree(&self, _tree: &str) -> Result<Vec<(String, TreeEntry)>, BackendError> {
            Self::unsupported()
        }
    }

    fn linear_chain(count: usize) -> (ChainBackend, CommitRecord) {
        let base = test_commit("base", None);
        let base_oid = base.oid.clone();
        let mut commits = HashMap::with_capacity(count.saturating_add(1));
        commits.insert(base_oid.clone(), base);
        let mut parent = base_oid;
        let mut head = None;
        for index in 0..count {
            let oid = format!("commit-{index}");
            let record = test_commit(&oid, Some(&parent));
            parent = oid;
            head = Some(record.clone());
            commits.insert(record.oid.clone(), record);
        }
        (
            ChainBackend { commits },
            head.expect("linear chain has a head"),
        )
    }

    #[test]
    fn linear_range_enforces_the_combined_output_commit_limit() {
        let (backend, head) = linear_chain(MAX_OUTPUT_COMMITS);
        let bounded = linear_range(&backend, "base..head", "base", head, 0)
            .expect("104,096 output commits are within the bound");
        assert_eq!(bounded.records.len(), MAX_OUTPUT_COMMITS);

        let (backend, head) = linear_chain(MAX_OUTPUT_COMMITS + 1);
        let error = linear_range(&backend, "base..head", "base", head, 0)
            .err()
            .expect("104,097 output commits must exceed the bound");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains("104096"));
    }

    #[test]
    fn commit_record_bounds_include_identity_and_headers() {
        let mut identity = test_commit("identity", Some("base"));
        identity.author.name = "x".repeat(MAX_COMMIT_OBJECT_BYTES);
        let error =
            validate_commit_record(&identity).expect_err("oversized identity must be rejected");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains("identities"));

        let mut headers = test_commit("headers", Some("base"));
        headers.extra_headers = vec![("x-header".to_owned(), vec![b'x'; MAX_COMMIT_OBJECT_BYTES])];
        let error =
            validate_commit_record(&headers).expect_err("oversized header must be rejected");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains("headers"));
    }

    #[test]
    fn tree_evidence_budget_rejects_exhaustion_without_large_materialization() {
        let mut visits = TreeTraversalBudget {
            entry_visits: MAX_TREE_ENTRY_VISITS,
            bytes: 0,
        };
        assert_eq!(
            visits.visit(0).expect_err("entry budget").code(),
            "repo.resources"
        );

        let mut bytes = RetainedEvidenceBudget {
            bytes: MAX_TREE_EVIDENCE_BYTES,
        };
        assert_eq!(
            bytes
                .retain(1, "tree evidence")
                .expect_err("evidence budget")
                .code(),
            "repo.resources"
        );
    }

    #[test]
    fn tree_change_evidence_rejects_exhaustion_without_large_materialization() {
        let entry = TreeEntry {
            oid: "blob".to_owned(),
            mode: 0o100_644,
        };
        let before = BTreeMap::from([("a.txt".to_owned(), entry.clone())]);
        let after = BTreeMap::from([(
            "a.txt".to_owned(),
            TreeEntry {
                oid: "other".to_owned(),
                ..entry
            },
        )]);
        let mut budget = TreeTraversalBudget {
            entry_visits: 0,
            bytes: MAX_TREE_EVIDENCE_BYTES,
        };
        let error = tree_changes(&before, &after, &mut budget, 0)
            .expect_err("tree change evidence must be bounded");
        assert_eq!(error.code(), "repo.resources");
    }

    #[test]
    fn flatten_tree_rejects_exhausted_budget_before_backend_read() {
        let (backend, _) = linear_chain(1);
        let mut budget = TreeTraversalBudget {
            entry_visits: MAX_TREE_ENTRY_VISITS,
            bytes: 0,
        };
        let error = flatten_tree(&backend, "tree", &mut budget, 0)
            .expect_err("exhausted traversal must reject before tree read");
        assert_eq!(error.code(), "repo.resources");
    }

    #[test]
    fn flatten_tree_accepts_repeated_subtree_oids_at_distinct_paths() {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("left/data.txt", b"same\n")
            .expect("left file");
        repository
            .write_file("right/data.txt", b"same\n")
            .expect("right file");
        repository.add_all().expect("stage files");
        let head = repository
            .commit_at("repeated subtree", BASE_TIME)
            .expect("commit");
        let left_tree = repository
            .git(&["rev-parse", &format!("{head}:left")])
            .expect("left tree")
            .trim()
            .to_owned();
        let right_tree = repository
            .git(&["rev-parse", &format!("{head}:right")])
            .expect("right tree")
            .trim()
            .to_owned();
        assert_eq!(left_tree, right_tree);

        let backend = Writer::open(repository.path(), Storage::Memory).expect("writer");
        let record = backend.read_commit(&head).expect("head record");
        let mut budget = TreeTraversalBudget::default();
        let entries = flatten_tree(&backend, &record.tree, &mut budget, 0).expect("flatten tree");
        assert!(entries.contains_key("left/data.txt"));
        assert!(entries.contains_key("right/data.txt"));
    }

    #[test]
    fn range_parser_requires_one_nonempty_separator() {
        assert!(matches!(parse_range("base..head"), Ok(("base", "head"))));
        for range in ["", "base", "..head", "base..", "base...head", "a..b..c"] {
            assert!(parse_range(range).is_err(), "{range}");
        }
        let message = |range| match parse_range(range) {
            Err(super::VerifyError::InvalidRange { message, .. }) => message,
            other => panic!("{range}: {other:?}"),
        };
        assert_eq!(message("base"), "expected exactly one separator");
        assert_eq!(
            message("a..b..c"),
            "expected non-empty base and head with exactly one separator"
        );
    }

    #[test]
    fn commit_message_match_preserves_canonical_trailing_newline() {
        let unit = crate::model::Unit {
            message: "subject".to_owned(),
            body: Some("body\n".to_owned()),
            paths: Vec::new(),
            hunks: Vec::new(),
        };
        assert!(canonical_commit_message_matches(&unit, "subject\n\nbody\n"));
        assert!(!canonical_commit_message_matches(&unit, "subject\n\nbody"));
        let malformed_subject = crate::model::Unit {
            message: "subject\n".to_owned(),
            body: None,
            paths: Vec::new(),
            hunks: Vec::new(),
        };
        assert!(canonical_commit_message_matches(
            &malformed_subject,
            "subject\n"
        ));
        assert!(!canonical_commit_message_matches(
            &malformed_subject,
            "subject\n\n"
        ));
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
        assert!(!VerifyOptions::default().allow_unsigned);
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
        let audit = audit_stable_scripts(4, &scripts).expect("bounded audit");
        assert!(!audit.overlap);
    }

    #[test]
    fn repeated_text_span_storage_stays_within_the_proof_budget() {
        let span = std::mem::size_of::<super::StableSpan>();
        let budget_spans = MAX_REPEATED_TEXT_PROOF_BYTES / span;
        let over_budget = |error: super::VerifyError| {
            assert_eq!(error.code(), "repo.resources");
            assert!(
                error.message().contains("repeated-text proof budget"),
                "{}",
                error.message()
            );
        };
        assert!(super::ensure_stable_span_budget(budget_spans, 0, 0, 0).is_ok());
        assert!(super::ensure_stable_span_budget(budget_spans - 6, 2, 2, 1).is_ok());
        over_budget(
            super::ensure_stable_span_budget(budget_spans - 6, 2, 2, 2).expect_err("one over"),
        );
        over_budget(super::ensure_stable_span_budget(usize::MAX, 1, 0, 0).expect_err("overflow"));

        // Labels alone over the budget fail before any label is allocated.
        over_budget(audit_stable_scripts(budget_spans + 1, &[]).expect_err("labels"));
        // One base line rewritten as a budget's worth of lines fails before
        // the replacement is reserved, however small the base is.
        let script = vec![vec![TextEdit {
            before_start: 0,
            before_end: 1,
            after_start: 0,
            after_end: budget_spans,
        }]];
        over_budget(audit_stable_scripts(4, &script).expect_err("replacement"));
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
    fn foreign_verify_allows_unsigned_history_with_warning() {
        let (repository, base, head, against) = split_history(false);
        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions {
                allow_unsigned: true,
                ..VerifyOptions::default()
            },
        )
        .expect("foreign verify");
        assert!(report.matches);
        assert_eq!(report.exit_code(), 0);
        assert!(report.findings.iter().any(|finding| {
            finding.code == "verify.signature"
                && finding.severity == Severity::Warn
                && finding.message.contains("accepted by --allow-unsigned")
        }));
    }

    #[test]
    fn verify_rejects_conflicting_signature_policies() {
        let (repository, base, head, against) = split_history(false);
        let error = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions {
                require_good_signature: true,
                allow_unsigned: true,
                ..VerifyOptions::default()
            },
        )
        .expect_err("conflicting signature policies");
        assert_eq!(error.code(), "usage");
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
