//! Backup listing.

use super::inventory as inventory_ops;
use super::prune;
use super::{AdminError, AdminSummary, BackupsReport, SlotRef};
use gitmonger_vcs::write::{BackendError, RefEdit, Storage, VcsBackend, Writer};
use std::path::Path;

/// List administrative refs and optionally remove old safe-to-prune slots.
///
/// A normal call is read-only.  `write` is accepted only with `prune`; this
/// keeps an accidental `backups --apply` from becoming a silent no-op with a
/// surprising authorization meaning.
///
/// # Errors
///
/// Returns a repository error for inspection or reference failures, or a
/// usage error when `write` is requested without `prune`.
pub fn backups(
    repository: &Path,
    prune: bool,
    keep: usize,
    write: bool,
) -> Result<BackupsReport, AdminError> {
    if write && !prune {
        return Err(AdminError::usage("backups --apply requires --prune"));
    }
    let storage = if write {
        Storage::Persistent
    } else {
        Storage::Memory
    };
    let mut backend = Writer::open(repository, storage).map_err(AdminError::from)?;
    // Persistent pruning shares the operation lock with replay and undo.  A
    // preview only reads through memory storage and remains unlocked.
    let _operation_lock = if write {
        Some(backend.acquire_operation_lock().map_err(AdminError::from)?)
    } else {
        None
    };
    backups_backend(&mut backend, prune, keep, write)
}

pub(super) fn backups_backend<B: VcsBackend>(
    backend: &mut B,
    prune: bool,
    keep: usize,
    write: bool,
) -> Result<BackupsReport, AdminError> {
    let inventory = inventory_ops::inventory(backend)?;
    let mut findings = inventory.findings;
    let valid = inventory_ops::valid_targets(backend, &inventory.entries, &mut findings);

    let groups = inventory_ops::group_slots(&inventory.entries);
    inventory_ops::append_orphan_findings(&groups, &mut findings);
    let orphaned = inventory_ops::orphan_count(&groups);

    let selected = if prune {
        let undoable = prune::newest_undoable_slots(backend, &groups, keep, &valid);
        prune::select_prune(&groups, keep, &valid, &undoable)
    } else {
        Vec::new()
    };
    let paired = groups
        .values()
        .filter(|members| inventory_ops::is_pair(members))
        .count();
    let report = BackupsReport {
        refs: inventory.entries.iter().map(SlotRef::to_report).collect(),
        findings,
        summary: AdminSummary {
            refs: inventory.all_refs,
            recognized: inventory.entries.len(),
            paired,
            malformed: inventory.malformed,
            orphaned,
            selected: selected.len(),
            removed: 0,
        },
        selected,
        removed: Vec::new(),
        applied: write && prune,
    };
    if write {
        return remove_selected_refs(backend, &inventory.entries, report);
    }
    Ok(report)
}

fn remove_selected_refs<B: VcsBackend>(
    backend: &mut B,
    entries: &[SlotRef],
    mut report: BackupsReport,
) -> Result<BackupsReport, AdminError> {
    let selected = prune::selected_ref_index(&report.selected)?;
    let runner = backend.runner().map_err(AdminError::from)?;
    for entry in entries {
        if !selected.contains(entry.name.as_str()) {
            continue;
        }
        let edit = RefEdit {
            name: entry.name.clone(),
            expected: Some(entry.oid.clone()),
            new: None,
        };
        if let Err(failure) = backend.edit_refs(&[edit], &runner) {
            drop(selected);
            return Err(partial_prune_error(failure, report));
        }
        report.removed.push(entry.name.clone());
        report.summary.removed = report.removed.len();
    }
    Ok(report)
}

fn partial_prune_error(failure: BackendError, report: BackupsReport) -> AdminError {
    let mut error = AdminError::from(failure);
    let detail = if report.removed.is_empty() {
        "no administrative refs were removed before the failure".to_owned()
    } else {
        format!(
            "already removed administrative refs: {}",
            report.removed.join(", ")
        )
    };
    error.message.push_str("; ");
    error.message.push_str(&detail);
    error.findings.clone_from(&report.findings);
    error.partial = Some(Box::new(report));
    error
}
