//! Completed-run discovery, verifying run and reparent chains before undo.

use super::{BackupKind, Completed, REPARENT_PREFIX, SlotRef};
use crate::limits::{
    MAX_DESCENDANT_COMMITS, MAX_DESCENDANT_MESSAGE_BYTES, MAX_DESCENDANT_MESSAGE_TOTAL_BYTES,
    MAX_PROVENANCE_PLAN_BYTES, MAX_PROVENANCE_TREE_BYTES,
};
use crate::util::same_non_signature_headers;
use crate::{PlanFormat, check_with_catalog, model};
use gitmonger_vcs::write::{CommitRecord, HunkEdit, VcsBackend};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn completed<B: VcsBackend>(
    backend: &B,
    backup: &SlotRef,
    run: &SlotRef,
    receipt: Option<&SlotRef>,
) -> Result<Completed, String> {
    if let Some(receipt) = receipt {
        return completed_reparent(backend, backup, run, receipt);
    }
    let source_tree = backend
        .tree_of(&backup.oid)
        .map_err(|error| error.to_string())?;
    let result_tree = backend
        .tree_of(&run.oid)
        .map_err(|error| error.to_string())?;
    if source_tree != result_tree {
        return Err(format!(
            "backup tree {source_tree} differs from run tree {result_tree}"
        ));
    }
    let plan_name = format!("refs/gitmonger/plans/{}", backup.oid);
    let plan_oid = backend
        .ref_value(&plan_name)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("published provenance `{plan_name}` is missing"))?;
    if !reaches(backend, &plan_oid, &backup.oid)? {
        return Err(format!(
            "provenance `{plan_name}` is not parented on backup {}",
            backup.oid
        ));
    }
    let plan_tree = backend
        .tree_of(&plan_oid)
        .map_err(|error| error.to_string())?;
    let tree = backend
        .read_tree_bounded(&plan_tree, MAX_PROVENANCE_TREE_BYTES)
        .map_err(|error| error.to_string())?;
    let Some((_, plan_entry)) = tree.iter().find(|(path, _)| path == "plan.toml") else {
        return Err("provenance tree has no plan.toml entry".to_owned());
    };
    if tree.len() != 1 || plan_entry.mode != 0o100_644 {
        return Err("provenance tree has unexpected entries".to_owned());
    }
    let plan_text = backend
        .read_blob_bounded(&plan_entry.oid, MAX_PROVENANCE_PLAN_BYTES)
        .map_err(|error| error.to_string())?;
    let plan_text = std::str::from_utf8(&plan_text)
        .map_err(|error| format!("plan provenance is not UTF-8: {error}"))?;
    let plan = model::parse(plan_text, PlanFormat::Toml)
        .map_err(|error| format!("plan provenance is invalid: {error}"))?;
    let snapshot = backend
        .inspect(&plan.meta.target, &plan.meta.base)
        .map_err(|error| error.to_string())?;
    if snapshot.target != backup.oid {
        return Err(format!(
            "plan target {} does not resolve to backup {}",
            plan.meta.target, backup.oid
        ));
    }
    let base = snapshot.base.clone();
    // The source target is intentionally no longer the current branch head:
    // a completed run points HEAD at its final commit.  The branch/dirty
    // guards happen in `undo_backend`; here the snapshot is used only for
    // deterministic plan coverage and policy validation.
    let mut coverage_snapshot = snapshot.clone();
    coverage_snapshot.head = Some(coverage_snapshot.target.clone());
    let catalog = crate::hunks::Catalog::read_for_plan(backend, &snapshot, &plan)
        .map_err(|error| error.to_string())?;
    let checked = check_with_catalog(&plan, &coverage_snapshot, &catalog);
    if !checked.ok() {
        return Err("published plan no longer passes coverage checks".to_owned());
    }
    if snapshot.target_tree != source_tree {
        return Err("published plan target tree differs from backup".to_owned());
    }
    verify_run_chain(backend, &run.oid, &plan, &base, &catalog)?;
    Ok(Completed {
        backup: backup.clone(),
        run: run.clone(),
    })
}

pub(super) fn completed_reparent<B: VcsBackend>(
    backend: &B,
    backup: &SlotRef,
    run: &SlotRef,
    receipt: &SlotRef,
) -> Result<Completed, String> {
    if receipt.kind != BackupKind::Reparent
        || receipt.oid.is_empty()
        || receipt.name != format!("{REPARENT_PREFIX}{}/{}", receipt.branch, receipt.slot)
    {
        return Err("reparent receipt ref has an invalid identity".to_owned());
    }
    let receipt_commit = backend
        .read_commit(&receipt.oid)
        .map_err(|error| error.to_string())?;
    checked_record_bytes(&receipt_commit)?;
    if receipt_commit.parents != vec![backup.oid.clone()] {
        return Err(format!(
            "reparent receipt {} must have backup {} as its only parent",
            receipt.name, backup.oid
        ));
    }
    let receipt_tree = receipt_commit.tree.clone();
    drop(receipt_commit);
    let plan = read_plan_from_tree(backend, &receipt_tree)?;
    let source_tree = backend
        .tree_of(&backup.oid)
        .map_err(|error| error.to_string())?;
    let result_tree = backend
        .tree_of(&run.oid)
        .map_err(|error| error.to_string())?;
    let snapshot = backend
        .inspect(&plan.meta.target, &plan.meta.base)
        .map_err(|error| error.to_string())?;
    let mut coverage_snapshot = snapshot.clone();
    coverage_snapshot.head = Some(coverage_snapshot.target.clone());
    coverage_snapshot.descendants = None;
    let catalog = crate::hunks::Catalog::read_for_plan(backend, &snapshot, &plan)
        .map_err(|error| error.to_string())?;
    let checked = check_with_catalog(&plan, &coverage_snapshot, &catalog);
    if !checked.ok() {
        return Err("captured reparent plan no longer passes split-prefix checks".to_owned());
    }
    let source_suffix = source_suffix(backend, &snapshot.target, &backup.oid)?;
    if source_suffix.is_empty() {
        return Err("reparent receipt source suffix is empty".to_owned());
    }
    let expected_count = plan
        .units
        .len()
        .checked_add(source_suffix.len())
        .ok_or_else(|| "reparent run commit count overflow".to_owned())?;
    let records = run_records(backend, &run.oid, &snapshot.base, expected_count)?;
    if records.len() != expected_count {
        return Err(format!(
            "reparent run has {} commits but expected {expected_count}",
            records.len()
        ));
    }
    let split_oid = records
        .get(
            plan.units
                .len()
                .checked_sub(1)
                .ok_or_else(|| "captured reparent plan contains no split units".to_owned())?,
        )
        .ok_or_else(|| "reparent run has no split prefix".to_owned())?;
    let split_oid = split_oid.clone();
    let split_record = backend
        .read_commit(&split_oid)
        .map_err(|error| error.to_string())?;
    checked_record_bytes(&split_record)?;
    if split_record.tree != snapshot.target_tree {
        return Err(format!(
            "split prefix tree {} differs from captured target tree {}",
            split_record.tree, snapshot.target_tree
        ));
    }
    drop(split_record);
    verify_run_chain(backend, &split_oid, &plan, &snapshot.base, &catalog)?;
    let rewritten = records
        .get(plan.units.len()..)
        .ok_or_else(|| "reparent run has no rewritten suffix".to_owned())?;
    verify_rewritten_suffix(backend, &source_suffix, rewritten, &split_oid)?;
    if result_tree != source_tree {
        return Err(format!(
            "rewritten final tree {result_tree} differs from original HEAD tree {source_tree}"
        ));
    }
    Ok(Completed {
        backup: backup.clone(),
        run: run.clone(),
    })
}

pub(super) fn read_plan_from_tree<B: VcsBackend>(
    backend: &B,
    tree_oid: &str,
) -> Result<crate::Plan, String> {
    let tree = backend
        .read_tree_bounded(tree_oid, MAX_PROVENANCE_TREE_BYTES)
        .map_err(|error| error.to_string())?;
    if tree.len() != 1 {
        return Err("provenance tree must contain exactly one entry".to_owned());
    }
    let Some((path, entry)) = tree.first() else {
        return Err("provenance tree has no plan.toml entry".to_owned());
    };
    if path != "plan.toml" || entry.mode != 0o100_644 {
        return Err("provenance tree must contain exactly one regular plan.toml".to_owned());
    }
    let text = backend
        .read_blob_bounded(&entry.oid, MAX_PROVENANCE_PLAN_BYTES)
        .map_err(|error| error.to_string())?;
    let text = std::str::from_utf8(&text)
        .map_err(|error| format!("plan provenance is not UTF-8: {error}"))?;
    model::parse(text, PlanFormat::Toml)
        .map_err(|error| format!("plan provenance is invalid: {error}"))
}

pub(super) fn checked_record_bytes(record: &CommitRecord) -> Result<usize, String> {
    crate::resource::record_bytes(record)
}

pub(super) fn source_suffix<B: VcsBackend>(
    backend: &B,
    target: &str,
    head: &str,
) -> Result<Vec<String>, String> {
    let mut current = backend
        .read_commit(head)
        .map_err(|error| error.to_string())?;
    let mut reverse = Vec::new();
    reverse
        .try_reserve(MAX_DESCENDANT_COMMITS)
        .map_err(|error| format!("source descendant suffix allocation failed: {error}"))?;
    let mut total_message_bytes = 0usize;
    let mut seen = BTreeSet::new();
    while current.oid != target {
        checked_record_bytes(&current)?;
        if reverse.len() >= MAX_DESCENDANT_COMMITS {
            return Err("source descendant suffix exceeds safety bound".to_owned());
        }
        if !seen.insert(current.oid.clone()) {
            return Err("source descendant suffix repeats a commit".to_owned());
        }
        if current.parents.len() != 1 {
            return Err(format!(
                "source descendant {} is not single-parent",
                current.oid
            ));
        }
        if current.message.len() > MAX_DESCENDANT_MESSAGE_BYTES {
            return Err(format!(
                "source descendant {} message exceeds {MAX_DESCENDANT_MESSAGE_BYTES} bytes",
                current.oid
            ));
        }
        total_message_bytes = total_message_bytes
            .checked_add(current.message.len())
            .ok_or_else(|| "source descendant message size overflow".to_owned())?;
        if total_message_bytes > MAX_DESCENDANT_MESSAGE_TOTAL_BYTES {
            return Err(format!(
                "source descendant messages exceed {MAX_DESCENDANT_MESSAGE_TOTAL_BYTES} bytes"
            ));
        }
        let parent = current
            .parents
            .first()
            .ok_or_else(|| "source descendant parent disappeared".to_owned())?
            .clone();
        reverse.push(current.oid.clone());
        drop(current);
        current = backend
            .read_commit(&parent)
            .map_err(|error| error.to_string())?;
    }
    reverse.reverse();
    Ok(reverse)
}

pub(super) fn run_records<B: VcsBackend>(
    backend: &B,
    head: &str,
    base: &str,
    expected_count: usize,
) -> Result<Vec<String>, String> {
    let mut current = backend
        .read_commit(head)
        .map_err(|error| error.to_string())?;
    let mut reverse = Vec::new();
    reverse
        .try_reserve_exact(expected_count)
        .map_err(|error| format!("reparent run allocation failed: {error}"))?;
    loop {
        checked_record_bytes(&current)?;
        if current.oid == base {
            break;
        }
        if reverse.len() >= expected_count {
            return Err("reparent run exceeds safety bound".to_owned());
        }
        if current.parents.len() != 1 {
            return Err("reparent run contains a merge or root commit".to_owned());
        }
        let parent = current
            .parents
            .first()
            .ok_or_else(|| "reparent run parent disappeared".to_owned())?
            .clone();
        reverse.push(current.oid.clone());
        drop(current);
        current = backend
            .read_commit(&parent)
            .map_err(|error| error.to_string())?;
    }
    reverse.reverse();
    Ok(reverse)
}

pub(super) fn verify_rewritten_suffix<B: VcsBackend>(
    backend: &B,
    source: &[String],
    rewritten: &[String],
    split: &str,
) -> Result<(), String> {
    if source.len() != rewritten.len() {
        return Err("rewritten suffix length differs from source suffix".to_owned());
    }
    let mut parent = split.to_owned();
    for (source_oid, rewritten_oid) in source.iter().zip(rewritten) {
        let source = backend
            .read_commit(source_oid)
            .map_err(|error| error.to_string())?;
        let source_bytes = checked_record_bytes(&source)?;
        let rewritten = backend
            .read_commit(rewritten_oid)
            .map_err(|error| error.to_string())?;
        let rewritten_bytes = checked_record_bytes(&rewritten)?;
        crate::resource::ensure_retained(source_bytes, rewritten_bytes)?;
        if rewritten.parents != vec![parent.clone()] {
            return Err(format!(
                "rewritten descendant {} has an unexpected parent",
                rewritten.oid
            ));
        }
        if rewritten.tree != source.tree
            || rewritten.message != source.message
            || rewritten.author != source.author
            || rewritten.committer != source.committer
            || !same_non_signature_headers(&rewritten.extra_headers, &source.extra_headers)
        {
            return Err(format!(
                "rewritten descendant {} does not preserve source metadata {}",
                rewritten.oid, source.oid
            ));
        }
        parent.clone_from(&rewritten.oid);
        drop(rewritten);
        drop(source);
    }
    Ok(())
}

pub(super) fn verify_run_chain<B: VcsBackend>(
    backend: &B,
    result: &str,
    plan: &crate::Plan,
    base: &str,
    catalog: &crate::hunks::Catalog,
) -> Result<(), String> {
    if plan.units.is_empty() {
        return Err("published plan contains no units".to_owned());
    }
    let mut current_oid = result.to_owned();
    let mut reverse = Vec::new();
    reverse
        .try_reserve_exact(plan.units.len())
        .map_err(|error| format!("run chain allocation failed: {error}"))?;
    let mut count = 0usize;
    loop {
        let current = backend
            .read_commit(&current_oid)
            .map_err(|error| error.to_string())?;
        checked_record_bytes(&current)?;
        if current.parents.len() != 1 {
            return Err("run contains a merge or root commit".to_owned());
        }
        count = count.saturating_add(1);
        if count > plan.units.len() {
            return Err("run has more commits than published plan units".to_owned());
        }
        let oid = current.oid.clone();
        let parent = current
            .parents
            .first()
            .ok_or_else(|| "run parent disappeared".to_owned())?;
        let parent = parent.clone();
        reverse.push(oid);
        if parent == base {
            break;
        }
        drop(current);
        current_oid = parent;
    }
    if count != plan.units.len() {
        return Err(format!(
            "run has {count} commits but published plan has {} units",
            plan.units.len()
        ));
    }
    reverse.reverse();
    let mut parent = base.to_owned();
    let mut selected = BTreeMap::new();
    for (unit, record_oid) in plan.units.iter().zip(reverse) {
        let record = backend
            .read_commit(&record_oid)
            .map_err(|error| error.to_string())?;
        checked_record_bytes(&record)?;
        let snapshot = backend
            .inspect(&record.oid, &parent)
            .map_err(|error| error.to_string())?;
        if snapshot.target_tree != record.tree {
            return Err(format!(
                "run commit {} reports tree {}, but its object tree is {}",
                record.oid, snapshot.target_tree, record.tree
            ));
        }
        let actual_paths = snapshot
            .changes
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<BTreeSet<_>>();
        let expected_paths = unit
            .assigned_paths()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        if actual_paths != expected_paths {
            return Err(format!(
                "run commit {} paths do not match published unit grouping",
                record.oid
            ));
        }
        let edits = crate::apply::hunk_edits(catalog, unit, &mut selected).map_err(|error| {
            format!(
                "run commit {} hunk provenance is invalid: {error}",
                record.oid
            )
        })?;
        for edit in &edits {
            verify_hunk_edit(backend, &record, edit, &snapshot.changes)?;
        }
        if record.message != commit_message(unit) {
            return Err(format!(
                "run commit {} message does not match published plan",
                record.oid
            ));
        }
        parent.clone_from(&record.oid);
    }
    Ok(())
}

pub(super) fn verify_hunk_edit<B: VcsBackend>(
    backend: &B,
    record: &CommitRecord,
    edit: &HunkEdit,
    actual_changes: &[gitmonger_vcs::ChangedEntry],
) -> Result<(), String> {
    let actual = actual_changes
        .iter()
        .find(|change| change.path == edit.path)
        .ok_or_else(|| {
            format!(
                "run commit {} is missing hunk path {}",
                record.oid, edit.path
            )
        })?;
    match (&edit.bytes, actual.after.as_ref()) {
        (None, None) => Ok(()),
        (None, Some(_)) => Err(format!(
            "run commit {} hunk path {} was expected to be deleted",
            record.oid, edit.path
        )),
        (Some(_), None) => Err(format!(
            "run commit {} hunk path {} is unexpectedly deleted",
            record.oid, edit.path
        )),
        (Some(expected), Some(after)) => {
            if after.mode != edit.mode {
                return Err(format!(
                    "run commit {} hunk path {} has mode {:o}, expected {:o}",
                    record.oid, edit.path, after.mode, edit.mode
                ));
            }
            let actual_bytes = backend
                .read_blob_bounded(&after.oid, expected.len())
                .map_err(|error| error.to_string())?;
            if actual_bytes != *expected {
                return Err(format!(
                    "run commit {} hunk path {} blob differs from cumulative hunk reconstruction",
                    record.oid, edit.path
                ));
            }
            Ok(())
        }
    }
}

pub(super) fn commit_message(unit: &crate::Unit) -> String {
    let mut message = unit.message.clone();
    if let Some(body) = &unit.body {
        message.push_str("\n\n");
        message.push_str(body);
    }
    if !message.ends_with('\n') {
        message.push('\n');
    }
    message
}

pub(super) fn reaches<B: VcsBackend>(
    backend: &B,
    start: &str,
    target: &str,
) -> Result<bool, String> {
    let mut current_oid = start.to_owned();
    for _ in 0..crate::limits::MAX_PROVENANCE_COMMITS {
        let current = backend
            .read_commit(&current_oid)
            .map_err(|error| error.to_string())?;
        checked_record_bytes(&current)?;
        if current.parents.len() != 1 {
            return Err(format!(
                "provenance commit {} is not single-parent",
                current.oid
            ));
        }
        if current
            .parents
            .first()
            .is_some_and(|parent| parent == target)
        {
            return Ok(true);
        }
        let Some(parent) = current.parents.first() else {
            return Ok(false);
        };
        let parent = parent.clone();
        drop(current);
        current_oid = parent;
    }
    Err(format!(
        "provenance parent chain exceeds {}-commit safety bound",
        crate::limits::MAX_PROVENANCE_COMMITS
    ))
}
