//! Ordinary split verification: input loading, the bounded source and
//! output records, and range parsing.

use super::{
    BTreeMap, ChangedEntry, CommitPathChange, Finding, HashSet, MAX_DESCENDANT_COMMITS,
    MAX_OUTPUT_COMMITS, MAX_SPLIT_COMMITS, Plan, RangeSyntax, RetainedEvidenceBudget, Severity,
    Summary, TREE_EVIDENCE_OVERHEAD, TreeEntry, VcsBackend, VerifiedCommit, VerifyError,
    VerifyOptions, VerifyReport,
};
use gitmonger_vcs::{CommitRecord, Snapshot};

pub(super) fn verify_ordinary_with_backend<B: VcsBackend>(
    backend: &B,
    inputs: VerifyInputs,
    receipt_error: Option<String>,
    options: &VerifyOptions,
) -> Result<VerifyReport, VerifyError> {
    let mut findings = Vec::new();
    if let Some(error) = receipt_error {
        findings.push(super::support::finding(
            "verify.plan_drift",
            Severity::Warn,
            None,
            None,
            format!("saved reparent plan record is unreadable: {error}"),
        ));
    }
    let proof = audit_output_proof(
        backend,
        &inputs,
        &inputs.snapshot.changes,
        None,
        options,
        &mut findings,
    )?;
    super::provenance::audit_provenance(
        backend,
        &inputs.against_oid,
        &inputs.base,
        &inputs.records,
        &proof.per_commit_changes,
        &mut findings,
        inputs.retained_commit_bytes,
    )?;

    Ok(assemble_report(inputs, findings, proof))
}

pub(super) struct OutputProof {
    verified_commits: Vec<VerifiedCommit>,
    pub(super) per_commit_changes: Vec<Vec<ChangedEntry>>,
    summary: Summary,
}

pub(super) fn audit_output_proof<B: VcsBackend>(
    backend: &B,
    inputs: &VerifyInputs,
    changes: &[ChangedEntry],
    prefix_count: Option<usize>,
    options: &VerifyOptions,
    findings: &mut Vec<Finding>,
) -> Result<OutputProof, VerifyError> {
    let source_changes = changes
        .iter()
        .map(|change| (change.path.as_str(), change))
        .collect::<BTreeMap<_, _>>();
    let mut audited = audit_records(
        backend,
        &inputs.records,
        &source_changes,
        options,
        prefix_count,
        findings,
    )?;
    if let Some(count) = prefix_count {
        // An incomplete split prefix cannot show which unit changed each path.
        let prefix_len = audited.per_commit_changes.get(..count).unwrap_or(&[]).len();
        audited.per_commit_changes.truncate(prefix_len);
    }
    let mut retained = RetainedEvidenceBudget {
        bytes: audited.evidence_bytes,
    };
    super::tree::append_unknown_output_findings(
        findings,
        &source_changes,
        &audited.per_commit_changes,
        &mut retained,
    )?;
    let output_changes = match prefix_count {
        Some(count) => prefix_output_changes(&audited.output_changes, count, retained.bytes)?,
        None => audited.output_changes,
    };
    super::tree::audit_coverage(backend, &source_changes, &output_changes, findings)?;
    if inputs.head_tree != inputs.against_tree {
        findings.push(super::support::finding(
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
    Ok(OutputProof {
        verified_commits: audited.verified_commits,
        per_commit_changes: audited.per_commit_changes,
        summary: Summary {
            units: inputs.records.len(),
            paths: source_changes.len(),
            // Each entry is a source path with at least one retained change.
            assigned: output_changes.len(),
        },
    })
}

pub(super) fn assemble_report(
    inputs: VerifyInputs,
    mut findings: Vec<Finding>,
    proof: OutputProof,
) -> VerifyReport {
    super::provenance::sort_findings(&mut findings);
    let mut report = VerifyReport {
        gate: None,
        findings,
        summary: proof.summary,
        base: inputs.base.oid,
        head: inputs.head_oid,
        against: inputs.against_oid,
        tree: inputs.head_tree,
        commits: proof.verified_commits,
        matches: false,
    };
    report.matches = report.exit_code() == 0;
    report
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
        let prefix_entries = entries.iter().filter(|entry| entry.commit <= count);
        for entry in prefix_entries {
            let entry_bytes = commit_path_change_evidence_bytes(entry)?;
            budget.retain(
                path.len()
                    .checked_add(TREE_EVIDENCE_OVERHEAD)
                    .and_then(|bytes| bytes.checked_add(entry_bytes))
                    .ok_or_else(|| {
                        super::repeated::allocation_error("reparent path accounting overflowed")
                    })?,
                "reparent path changes",
            )?;
            prefix.try_reserve(1).map_err(|error| {
                super::repeated::allocation_error(&format!("reparent path changes: {error}"))
            })?;
            prefix.push(entry.clone());
        }
        if !prefix.is_empty() {
            retained.insert(path.clone(), prefix);
        }
    }
    Ok(retained)
}

pub(super) struct VerifyInputs {
    pub(super) base: CommitRecord,
    pub(super) head_oid: String,
    pub(super) head_tree: String,
    pub(super) against_oid: String,
    pub(super) against_tree: String,
    pub(super) records: Vec<CommitRecord>,
    pub(super) retained_commit_bytes: usize,
    pub(super) snapshot: Snapshot,
}

pub(super) struct BoundedRecords {
    pub(super) records: Vec<CommitRecord>,
    pub(super) retained_commit_bytes: usize,
}

pub(super) struct SourceSuffix {
    pub(super) oids: Vec<String>,
}

pub(super) struct ReparentReceipt {
    pub(super) plan: Option<Plan>,
    pub(super) error: Option<String>,
}

pub(super) fn load_inputs<B: VcsBackend>(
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

pub(super) fn changed_entry_evidence_bytes(change: &ChangedEntry) -> Result<usize, VerifyError> {
    path_entry_evidence_bytes(&change.path, change.before.as_ref(), change.after.as_ref())
}

pub(super) fn commit_path_change_evidence_bytes(
    change: &CommitPathChange,
) -> Result<usize, VerifyError> {
    path_entry_evidence_bytes("", change.before.as_ref(), change.after.as_ref())
}

pub(super) fn path_entry_evidence_bytes(
    path: &str,
    before: Option<&TreeEntry>,
    after: Option<&TreeEntry>,
) -> Result<usize, VerifyError> {
    let mut bytes = path
        .len()
        .checked_add(TREE_EVIDENCE_OVERHEAD)
        .ok_or_else(|| super::repeated::allocation_error("tree path accounting overflowed"))?;
    for entry in [before, after].into_iter().flatten() {
        bytes = bytes
            .checked_add(entry.oid.len())
            .and_then(|bytes| bytes.checked_add(TREE_EVIDENCE_OVERHEAD))
            .ok_or_else(|| super::repeated::allocation_error("tree entry accounting overflowed"))?;
    }
    Ok(bytes)
}

fn audit_records<B: VcsBackend>(
    backend: &B,
    records: &[CommitRecord],
    source_paths: &BTreeMap<&str, &ChangedEntry>,
    options: &VerifyOptions,
    descendant_start: Option<usize>,
    findings: &mut Vec<Finding>,
) -> Result<AuditedRecords, VerifyError> {
    let mut output_changes = BTreeMap::<String, Vec<CommitPathChange>>::new();
    let mut per_commit_changes = Vec::new();
    let mut verified_commits = Vec::new();
    let mut evidence = RetainedEvidenceBudget::default();
    findings.try_reserve(records.len()).map_err(|error| {
        super::repeated::allocation_error(&format!("verification findings: {error}"))
    })?;
    for (commit_index, record) in records.iter().enumerate() {
        let signature = backend
            .signature_state(&record.oid)
            .map_err(VerifyError::Backend)?;
        evidence.retain(
            record
                .oid
                .len()
                .checked_add(TREE_EVIDENCE_OVERHEAD)
                .ok_or_else(|| {
                    super::repeated::allocation_error("verified commit accounting overflowed")
                })?,
            "commit evidence",
        )?;
        verified_commits.try_reserve(1).map_err(|error| {
            super::repeated::allocation_error(&format!("verified commits: {error}"))
        })?;
        verified_commits.push(VerifiedCommit {
            oid: record.oid.clone(),
            signature,
        });
        let position = commit_index.checked_add(1).ok_or_else(|| {
            super::repeated::allocation_error("verification commit index overflow")
        })?;
        let (unit, label) = if let Some(start) = descendant_start
            && let Some(descendant) = commit_index.checked_sub(start)
        {
            let descendant = descendant.checked_add(1).ok_or_else(|| {
                super::repeated::allocation_error("verification descendant index overflow")
            })?;
            (None, format!("descendant {descendant}"))
        } else {
            (Some(position), "commit".to_owned())
        };
        super::provenance::append_signature_finding(
            findings,
            unit,
            &label,
            &record.oid,
            signature,
            options.require_good_signature,
            options.allow_unsigned,
        );
        let changes = super::tree::commit_changes(backend, record, evidence.bytes)?;
        for change in &changes {
            evidence.retain(changed_entry_evidence_bytes(change)?, "path changes")?;
            if source_paths.contains_key(change.path.as_str()) {
                evidence.retain(changed_entry_evidence_bytes(change)?, "path audit")?;
                let retained = output_changes.entry(change.path.clone()).or_default();
                retained.try_reserve(1).map_err(|error| {
                    super::repeated::allocation_error(&format!("path audit changes: {error}"))
                })?;
                retained.push(CommitPathChange {
                    commit: position,
                    before: change.before.clone(),
                    after: change.after.clone(),
                });
            }
        }
        per_commit_changes.try_reserve(1).map_err(|error| {
            super::repeated::allocation_error(&format!("per-commit changes: {error}"))
        })?;
        per_commit_changes.push(changes);
    }
    Ok(AuditedRecords {
        verified_commits,
        output_changes,
        per_commit_changes,
        evidence_bytes: evidence.bytes,
    })
}

pub(super) fn parse_range(range: &str) -> Result<(&str, &str), VerifyError> {
    match gitmonger_vcs::inspect::range_syntax(range) {
        RangeSyntax::TwoDot { base, head } => Ok((base, head)),
        RangeSyntax::Revision => Err(invalid_range(range, "expected exactly one separator")),
        RangeSyntax::Malformed => Err(invalid_range(
            range,
            "expected non-empty base and head with exactly one separator",
        )),
    }
}

pub(super) fn invalid_range(range: &str, message: &str) -> VerifyError {
    VerifyError::InvalidRange {
        range: range.to_owned(),
        message: message.to_owned(),
    }
}

pub(super) fn validate_commit_record(record: &CommitRecord) -> Result<usize, VerifyError> {
    crate::resource::record_bytes(record).map_err(|message| VerifyError::Resources { message })
}

pub(super) fn account_commit_record(
    record: &CommitRecord,
    retained_bytes: &mut usize,
) -> Result<(), VerifyError> {
    let bytes = validate_commit_record(record)?;
    add_retained_commit_bytes(retained_bytes, bytes)
}

pub(super) fn add_retained_commit_bytes(
    retained_bytes: &mut usize,
    bytes: usize,
) -> Result<(), VerifyError> {
    crate::resource::add_retained(retained_bytes, bytes)
        .map_err(|message| VerifyError::Resources { message })
}

pub(super) fn linear_range<B: VcsBackend>(
    backend: &B,
    range: &str,
    base_oid: &str,
    head_record: CommitRecord,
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
        seen.try_reserve(1).map_err(|error| {
            super::repeated::allocation_error(&format!("verification traversal set: {error}"))
        })?;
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
        records.try_reserve(1).map_err(|error| {
            super::repeated::allocation_error(&format!("verification commit records: {error}"))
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
    Ok(BoundedRecords {
        records,
        retained_commit_bytes,
    })
}
