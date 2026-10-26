//! Reparent verification: the receipt, the source suffix and the rewritten
//! outputs.

use super::{
    AuditedRecords, BTreeMap, BTreeSet, ChangedEntry, CommitPathChange, Finding, HashSet,
    MAX_DESCENDANT_COMMITS, MAX_PROVENANCE_PLAN_BYTES, MAX_SPLIT_COMMITS, MAX_TREE_OBJECT_BYTES,
    Plan, PlanFormat, REPARENT_PREFIX, ReparentReceipt, RetainedEvidenceBudget, Severity,
    SourceSuffix, Summary, TREE_EVIDENCE_OVERHEAD, VcsBackend, VerifyError, VerifyInputs,
    VerifyOptions, VerifyReport,
};
use crate::model;
use gitmonger_vcs::{CommitRecord, Snapshot};

pub(super) fn verify_reparent_with_backend<B: VcsBackend>(
    backend: &B,
    inputs: VerifyInputs,
    plan: &Plan,
    receipt_error: Option<String>,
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
    let source_target_bytes = super::ordinary::validate_commit_record(&source_target)?;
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
        receipt_error,
        &mut findings,
    );
    super::provenance::sort_findings(&mut findings);
    let mut report = reparent_report(inputs, findings, audit);
    report.matches = report.exit_code() == 0;
    Ok(report)
}

pub(super) fn reparent_source_records<B: VcsBackend>(
    backend: &B,
    inputs: &VerifyInputs,
    plan: &Plan,
) -> Result<(Snapshot, String, SourceSuffix), VerifyError> {
    let split_snapshot = backend
        .inspect(&plan.meta.target, &plan.meta.base)
        .map_err(VerifyError::Backend)?;
    let (source_target_oid, source_target_bytes) = {
        let source_target = backend
            .read_commit(&split_snapshot.target)
            .map_err(VerifyError::Backend)?;
        let bytes = super::ordinary::validate_commit_record(&source_target)?;
        (source_target.oid.clone(), bytes)
    };
    ensure_source_record_budget(inputs, &source_target_oid, source_target_bytes)?;
    let mut output_oids = HashSet::new();
    output_oids
        .try_reserve(inputs.records.len())
        .map_err(|error| {
            super::repeated::allocation_error(&format!("reparent output OIDs: {error}"))
        })?;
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

pub(super) fn ensure_source_record_budget(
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

pub(super) fn validate_reparent_counts(
    split_count: usize,
    suffix_count: usize,
    output_count: usize,
    findings: &mut Vec<Finding>,
) -> Result<(), VerifyError> {
    if split_count == 0 {
        findings.push(super::support::finding(
            "verify.reparent",
            Severity::Error,
            None,
            None,
            "captured reparent plan contains no split units".to_owned(),
        ));
    }
    if suffix_count == 0 {
        findings.push(super::support::finding(
            "verify.reparent",
            Severity::Error,
            None,
            None,
            "matching reparent receipt has an empty source suffix".to_owned(),
        ));
    }
    let expected_count = split_count
        .checked_add(suffix_count)
        .ok_or_else(|| super::repeated::allocation_error("reparent commit count overflow"))?;
    if output_count != expected_count {
        findings.push(super::support::finding(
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

pub(super) fn reparent_report(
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

pub(super) fn audit_reparent_outputs<B: VcsBackend>(
    backend: &B,
    inputs: &VerifyInputs,
    split_snapshot: &Snapshot,
    split_count: usize,
    source_suffix: &SourceSuffix,
    options: &VerifyOptions,
    findings: &mut Vec<Finding>,
) -> Result<ReparentAudit, VerifyError> {
    let source_paths = super::ordinary::source_changes(split_snapshot.changes.clone());
    let source_path_set = source_paths.keys().cloned().collect::<BTreeSet<_>>();
    let audited = super::ordinary::audit_records(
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
    super::tree::append_unknown_output_findings(
        findings,
        &source_path_set,
        prefix_per_commit,
        &mut retained,
    )?;
    let prefix_changes =
        prefix_output_changes(&audited.output_changes, split_count, retained.bytes)?;
    super::tree::audit_coverage(backend, &source_paths, &prefix_changes, findings)?;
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
    let split_head = split_count
        .checked_sub(1)
        .and_then(|index| inputs.records.get(index));
    match split_head {
        Some(split) if split.tree != split_snapshot.target_tree => {
            findings.push(super::support::finding(
                "verify.reparent",
                Severity::Error,
                None,
                None,
                format!(
                    "split-prefix tree {} differs from captured target tree {}",
                    split.tree, split_snapshot.target_tree
                ),
            ));
        }
        None if split_count != 0 => findings.push(super::support::finding(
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
        split_head,
        findings,
    )?;
    Ok(ReparentAudit {
        audited,
        source_path_set,
        prefix_changes,
    })
}

pub(super) fn append_reparent_plan_findings<B: VcsBackend>(
    backend: &B,
    context: &ReparentPlanContext<'_>,
    receipt_error: Option<String>,
    findings: &mut Vec<Finding>,
) {
    let mut drift = Vec::new();
    match crate::hunks::Catalog::read_for_plan(backend, context.split_snapshot, context.plan) {
        Ok(catalog) => super::provenance::compare_plan(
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
        Err(error) => findings.push(super::support::finding(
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
        super::provenance::append_plan_drift(findings, drift);
    }
}

pub(super) struct ReparentAudit {
    audited: AuditedRecords,
    source_path_set: BTreeSet<String>,
    prefix_changes: BTreeMap<String, Vec<CommitPathChange>>,
}

pub(super) struct ReparentPlanContext<'a> {
    plan: &'a Plan,
    split_snapshot: &'a Snapshot,
    source_target: &'a CommitRecord,
    inputs: &'a VerifyInputs,
    split_count: usize,
    prefix_per_commit: &'a [Vec<ChangedEntry>],
}

pub(super) fn prefix_output_changes(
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
            let entry_bytes = super::ordinary::commit_path_change_evidence_bytes(entry)?;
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

pub(super) fn reparent_source_suffix<B: VcsBackend>(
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
        seen.try_reserve(1).map_err(|error| {
            super::repeated::allocation_error(&format!("verification traversal set: {error}"))
        })?;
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
        let bytes = super::ordinary::validate_commit_record(&current)?;
        crate::resource::add_retained(&mut source_bytes, bytes)
            .map_err(|message| VerifyError::Resources { message })?;
        if !output_oids.contains(current.oid.as_str()) {
            crate::resource::ensure_retained(retained_commit_bytes, bytes)
                .map_err(|message| VerifyError::Resources { message })?;
        }
        let parent = current
            .parents
            .first()
            .ok_or_else(|| {
                super::repeated::allocation_error("source descendant parent disappeared")
            })?
            .clone();
        reverse.try_reserve(1).map_err(|error| {
            super::repeated::allocation_error(&format!("source descendant records: {error}"))
        })?;
        reverse.push(current.oid.clone());
        drop(current);
        current = backend.read_commit(&parent).map_err(VerifyError::Backend)?;
    }
    reverse.reverse();
    Ok(SourceSuffix { oids: reverse })
}

pub(super) fn discover_reparent_receipt<B: VcsBackend>(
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
        let bytes = super::ordinary::validate_commit_record(&commit)?;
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

pub(super) fn read_plan_from_receipt<B: VcsBackend>(
    backend: &B,
    receipt: &CommitRecord,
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

pub(super) fn compare_reparent_suffix<B: VcsBackend>(
    backend: &B,
    source_oids: &[String],
    rewritten: &[CommitRecord],
    split: Option<&CommitRecord>,
    findings: &mut Vec<Finding>,
) -> Result<(), VerifyError> {
    let Some(split) = split else {
        findings.push(super::support::finding(
            "verify.reparent",
            Severity::Error,
            None,
            None,
            "reparent output has no split-prefix head".to_owned(),
        ));
        return Ok(());
    };
    if source_oids.len() != rewritten.len() {
        findings.push(super::support::finding(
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
        super::ordinary::validate_commit_record(&source)?;
        let Some(expected_parent) = rewritten.parents.first() else {
            findings.push(super::support::finding(
                "verify.reparent",
                Severity::Error,
                None,
                None,
                format!("rewritten descendant {} has no parent", rewritten.oid),
            ));
            continue;
        };
        if rewritten.parents.len() != 1 || expected_parent != &parent {
            findings.push(super::support::finding(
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
            || !crate::commit_headers::same_non_signature_headers(
                &rewritten.extra_headers,
                &source.extra_headers,
            )
        {
            findings.push(super::support::finding(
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
