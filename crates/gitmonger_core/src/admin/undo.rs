//! Undo of a completed run, with publication rollback and working-tree
//! restore.

use super::{AdminError, BackupKind, Completed, SlotKey, SlotRef, UndoReport};
use crate::check::Finding;
use gitmonger_vcs::write::{RefEdit, Storage, VcsBackend, Writer};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

/// Restore the newest completed replay slot for the current branch.
///
/// The default is a read-only preview.  A write first checks out the backup
/// tree while `HEAD` still names the run result, then performs one expected
/// value branch update.  If that compare-and-swap fails, the tree is restored
/// only when the repository still permits a safe owned cleanup.
///
/// # Errors
///
/// Returns a repository error for a detached or dirty work-tree, an absent or
/// incomplete completed slot, a concurrent branch movement, or a failed
/// checkout/reference operation.
pub fn undo(repository: &Path, write: bool) -> Result<UndoReport, AdminError> {
    let storage = if write {
        Storage::Persistent
    } else {
        Storage::Memory
    };
    let mut backend = Writer::open(repository, storage).map_err(AdminError::from)?;
    // Hold the lock before reading state, inventory, or provenance so an undo
    // cannot race a persistent apply or prune between its snapshots and CAS.
    let _operation_lock = if write {
        Some(backend.acquire_operation_lock().map_err(AdminError::from)?)
    } else {
        None
    };
    undo_backend(&mut backend, write)
}

pub(super) fn undo_backend(backend: &mut Writer, write: bool) -> Result<UndoReport, AdminError> {
    let state = backend.state().map_err(AdminError::from)?;
    let branch = state
        .branch
        .clone()
        .ok_or_else(|| AdminError::repository("repo.detached", "HEAD is detached"))?;
    if state.dirty {
        return Err(AdminError::repository(
            "repo.dirty",
            "working copy is dirty",
        ));
    }
    let head = state
        .head
        .clone()
        .ok_or_else(|| AdminError::repository("repo.unborn", "current branch has no commit"))?;
    let short = super::short_branch(&branch)?;
    let inventory = super::inventory(backend)?;
    let mut findings = inventory.findings.clone();
    let _valid = super::valid_targets(backend, &inventory.entries, &mut findings);
    let groups = super::group_slots(&inventory.entries);
    super::append_orphan_findings(&groups, &mut findings);
    let completed = find_completed(backend, &groups, short, &mut findings)?;

    if head != completed.run.oid {
        let mut error = AdminError::repository(
            "repo.undo_stale",
            format!(
                "branch `{branch}` points to {head}, expected run {}",
                completed.run.oid
            ),
        );
        error.findings = findings;
        return Err(error);
    }

    // Re-read the state immediately before the operation.  This is the
    // explicit current-branch guard required by the ref protocol.
    let before_write = backend.state().map_err(AdminError::from)?;
    if before_write.branch.as_deref() != Some(branch.as_str())
        || before_write.head.as_deref() != Some(completed.run.oid.as_str())
        || before_write.dirty
    {
        let mut error = AdminError::repository(
            "repo.branch_moved",
            "branch, HEAD, or working copy changed before undo",
        );
        error.findings = findings;
        return Err(error);
    }

    let summary = super::summary_for_inventory(&inventory, &groups);
    let mut report = UndoReport {
        findings,
        summary,
        branch: branch.clone(),
        from: completed.run.oid.clone(),
        to: completed.backup.oid.clone(),
        backup_ref: completed.backup.name.clone(),
        run_ref: completed.run.name.clone(),
        applied: false,
    };
    if !write {
        return Ok(report);
    }
    apply_undo_write(backend, &mut report, &completed)?;
    Ok(report)
}

pub(super) fn find_completed<B: VcsBackend>(
    backend: &B,
    groups: &BTreeMap<SlotKey, Vec<&SlotRef>>,
    branch: &str,
    findings: &mut Vec<Finding>,
) -> Result<Completed, AdminError> {
    for members in super::groups_for_branch(groups, branch) {
        let Some((backup, run)) = super::pair(members) else {
            continue;
        };
        let receipt = members
            .iter()
            .copied()
            .find(|entry| entry.kind == BackupKind::Reparent);
        match super::reparent::completed(backend, backup, run, receipt) {
            Ok(completed) => return Ok(completed),
            Err(detail) => findings.push(super::finding(
                "admin.incomplete_slot",
                format!("slot {branch}/{} is not completed: {detail}", backup.slot),
            )),
        }
    }
    let mut error = AdminError::repository(
        "repo.undo_no_completed_backup",
        format!("no completed backup is available for branch `{branch}`"),
    );
    error.findings.clone_from(findings);
    Err(error)
}

pub(super) fn apply_undo_write(
    backend: &mut Writer,
    report: &mut UndoReport,
    completed: &Completed,
) -> Result<(), AdminError> {
    let runner = backend
        .runner()
        .map_err(|error| super::with_findings(AdminError::from(error), &report.findings))?;
    let checkout_result = backend.checkout_tree(&completed.run.oid, &completed.backup.oid);
    if let Err(error) = checkout_result {
        return Err(super::with_findings(
            AdminError::from(error),
            &report.findings,
        ));
    }
    let edit = backend.edit_refs(
        &[RefEdit {
            name: report.branch.clone(),
            expected: Some(completed.run.oid.clone()),
            new: Some(completed.backup.oid.clone()),
        }],
        &runner,
    );
    if let Err(error) = edit {
        let mut admin_error = super::with_findings(AdminError::from(error), &report.findings);
        preserve_after_failed_publication(backend, &report.branch, completed, &mut admin_error);
        return Err(admin_error);
    }
    let after = match backend.state() {
        Ok(state) => state,
        Err(error) => {
            let mut admin_error = super::with_findings(AdminError::from(error), &report.findings);
            rollback_published_undo(backend, &report.branch, completed, &mut admin_error);
            return Err(admin_error);
        }
    };
    if after.branch.as_deref() != Some(report.branch.as_str())
        || after.head.as_deref() != Some(completed.backup.oid.as_str())
        || after.dirty
    {
        let mut error = AdminError::repository(
            "repo.undo_postcondition",
            "branch or working copy changed after undo publication",
        );
        error.findings.clone_from(&report.findings);
        rollback_published_undo(backend, &report.branch, completed, &mut error);
        return Err(error);
    }
    report.applied = true;
    Ok(())
}

pub(super) fn preserve_after_failed_publication(
    backend: &mut Writer,
    branch: &str,
    completed: &Completed,
    error: &mut AdminError,
) {
    match backend.ref_value(branch) {
        Ok(Some(current)) if current == completed.run.oid => {
            restore_working_tree(backend, completed, error);
        }
        Ok(Some(current)) => {
            let _ = write!(
                error.message,
                "; branch {branch} now names {current} without confirmed publication ownership; ref and working tree left untouched"
            );
        }
        Ok(None) => {
            let _ = write!(
                error.message,
                "; branch {branch} disappeared; ref and working tree left untouched"
            );
        }
        Err(failure) => {
            let _ = write!(
                error.message,
                "; cannot inspect branch {branch}: {failure}; working tree left untouched"
            );
        }
    }
}

pub(super) fn rollback_published_undo(
    backend: &mut Writer,
    branch: &str,
    completed: &Completed,
    error: &mut AdminError,
) {
    match backend.ref_value(branch) {
        Ok(Some(current)) if current == completed.backup.oid => match backend.runner() {
            Ok(runner) => {
                if let Err(failure) = backend.edit_refs(
                    &[RefEdit {
                        name: branch.to_owned(),
                        expected: Some(completed.backup.oid.clone()),
                        new: Some(completed.run.oid.clone()),
                    }],
                    &runner,
                ) {
                    let _ = write!(error.message, "; cannot restore branch {branch}: {failure}");
                }
            }
            Err(failure) => {
                let _ = write!(
                    error.message,
                    "; cannot restore branch {branch}: runner unavailable: {failure}"
                );
            }
        },
        Ok(Some(current)) => {
            let _ = write!(
                error.message,
                "; branch {branch} changed concurrently to {current}; ref left untouched"
            );
        }
        Ok(None) => {
            let _ = write!(
                error.message,
                "; branch {branch} disappeared; ref left untouched"
            );
        }
        Err(failure) => {
            let _ = write!(error.message, "; cannot inspect branch {branch}: {failure}");
        }
    }

    restore_working_tree(backend, completed, error);
}

pub(super) fn restore_working_tree(
    backend: &mut Writer,
    completed: &Completed,
    error: &mut AdminError,
) {
    // `read-tree` itself refuses tracked or untracked changes, so this call
    // cannot overwrite new user dirt introduced during recovery.
    if let Err(failure) = backend.checkout_tree(&completed.backup.oid, &completed.run.oid) {
        let _ = write!(error.message, "; cannot restore working tree: {failure}");
    }
}
