//! Backup listing.

use super::prune::{select_prune, selected_ref_index};
use super::{
    AdminError, AdminSummary, BackupsReport, SlotRef, append_orphan_findings, group_slots,
    inventory, is_pair, orphan_count, valid_targets,
};
use gitmonger_vcs::write::{RefEdit, VcsBackend};

pub(super) fn backups_backend<B: VcsBackend>(
    backend: &mut B,
    prune: bool,
    keep: usize,
    write: bool,
) -> Result<BackupsReport, AdminError> {
    let inventory = inventory(backend)?;
    let mut findings = inventory.findings.clone();
    let valid = valid_targets(backend, &inventory.entries, &mut findings);

    let groups = group_slots(&inventory.entries);
    append_orphan_findings(&groups, &mut findings);
    let orphaned = orphan_count(&groups);

    let selected = if prune {
        select_prune(&groups, keep, &valid)
    } else {
        Vec::new()
    };
    let selected_index = if write {
        Some(selected_ref_index(&selected)?)
    } else {
        None
    };
    let paired = groups.values().filter(|members| is_pair(members)).count();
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
                    refs: inventory.entries.iter().map(SlotRef::report).collect(),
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
        refs: inventory.entries.iter().map(SlotRef::report).collect(),
        findings,
        summary,
        selected,
        removed,
        applied: write && prune,
    })
}
