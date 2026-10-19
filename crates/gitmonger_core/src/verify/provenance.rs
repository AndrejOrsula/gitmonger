//! Provenance, signature and plan-drift findings, and their ordering.

use super::ordinary::validate_commit_record;
use super::{
    BTreeMap, BTreeSet, ChangedEntry, Finding, HunkEdit, MAX_PROVENANCE_PLAN_BYTES,
    MAX_TREE_OBJECT_BYTES, Plan, PlanFormat, Severity, SignatureDisposition, VcsBackend,
    VerifyError, classify_verify_signature, finding,
};
use crate::model;
use std::fmt::Write as _;

pub(super) fn append_signature_finding(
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

pub(super) fn audit_provenance<B: VcsBackend>(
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

pub(super) fn ensure_provenance_target<B: VcsBackend>(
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

pub(super) fn audit_provenance_chain<B: VcsBackend>(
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

pub(super) fn compare_plan<B: VcsBackend>(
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

pub(super) fn compare_hunk_edit<B: VcsBackend>(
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

pub(super) fn canonical_commit_message_matches(unit: &crate::model::Unit, actual: &str) -> bool {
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

pub(super) fn append_plan_drift(findings: &mut Vec<Finding>, details: Vec<String>) {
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

pub(super) fn sort_findings(findings: &mut [Finding]) {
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
