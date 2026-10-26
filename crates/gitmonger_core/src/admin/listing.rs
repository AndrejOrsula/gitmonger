//! Backup listing.

use super::inventory as inventory_ops;
use super::prune;
use super::{AdminError, AdminSummary, BackupsReport, SlotRef};
use gitmonger_vcs::write::{RefEdit, Storage, VcsBackend, Writer};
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
    let mut findings = inventory.findings.clone();
    let valid = inventory_ops::valid_targets(backend, &inventory.entries, &mut findings);

    let groups = inventory_ops::group_slots(&inventory.entries);
    inventory_ops::append_orphan_findings(&groups, &mut findings);
    let orphaned = inventory_ops::orphan_count(&groups);

    let selected = if prune {
        prune::select_prune(&groups, keep, &valid)
    } else {
        Vec::new()
    };
    let selected_index = if write {
        Some(prune::selected_ref_index(&selected)?)
    } else {
        None
    };
    let paired = groups
        .values()
        .filter(|members| inventory_ops::is_pair(members))
        .count();
    let mut removed = Vec::new();
    if write {
        let runner = backend.runner().map_err(AdminError::from)?;
        for entry in &inventory.entries {
            if !selected_index
                .as_ref()
                .is_some_and(|names| names.contains(entry.name.as_str()))
            {
                continue;
            }
            if let Err(failure) = backend.edit_refs(
                &[RefEdit {
                    name: entry.name.clone(),
                    expected: Some(entry.oid.clone()),
                    new: None,
                }],
                &runner,
            ) {
                let mut error = AdminError::from(failure);
                let detail = if removed.is_empty() {
                    "no administrative refs were removed before the failure".to_owned()
                } else {
                    format!(
                        "already removed administrative refs: {}",
                        removed.join(", ")
                    )
                };
                error.message.push_str("; ");
                error.message.push_str(&detail);
                error.findings.clone_from(&findings);
                error.partial = Some(Box::new(BackupsReport {
                    refs: inventory.entries.iter().map(SlotRef::to_report).collect(),
                    findings: findings.clone(),
                    summary: AdminSummary {
                        refs: inventory.all_refs,
                        recognized: inventory.entries.len(),
                        paired,
                        malformed: inventory.malformed,
                        orphaned,
                        selected: selected.len(),
                        removed: removed.len(),
                    },
                    selected: selected.clone(),
                    removed: removed.clone(),
                    applied: true,
                }));
                return Err(error);
            }
            removed.push(entry.name.clone());
        }
    }

    let summary = AdminSummary {
        refs: inventory.all_refs,
        recognized: inventory.entries.len(),
        paired,
        malformed: inventory.malformed,
        orphaned,
        selected: selected.len(),
        removed: removed.len(),
    };
    Ok(BackupsReport {
        refs: inventory.entries.iter().map(SlotRef::to_report).collect(),
        findings,
        summary,
        selected,
        removed,
        applied: write && prune,
    })
}
