//! Undo of a completed run, with publication rollback and working-tree
//! restore.

use super::{AdminError, BackupKind, Completed, SlotKey, SlotRef, UndoReport};
use crate::check::Finding;
use gitmonger_vcs::write::{BackendError, RefEdit, Storage, VcsBackend, Writer};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

/// Disposition when recovery touched neither the branch nor the work-tree.
/// Disposition when recovery leaves the ref alone. Undo has already checked
/// out the backup tree by then, so the working tree is not where it started.
fn untouched(completed: &Completed) -> String {
    format!("ref left untouched; {}", not_moved_back(completed))
}

/// Working-tree disposition when recovery does not move it back to the run.
fn not_moved_back(completed: &Completed) -> String {
    format!(
        "working tree not moved back from backup {}",
        completed.backup.oid
    )
}
/// Safe next step after a failed undo, matching the documented recovery.
const RECOVERY_STEP: &str = "keep backup and run refs; inspect branch, HEAD, working copy and `gitmonger backups` before retrying";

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

/// Work-tree checkout consumed by undo publication and rollback.
///
/// The public [`VcsBackend`] trait has no tree-to-tree checkout, and adding a
/// required method would break custom backends.  This crate-private seam keeps
/// production on [`Writer::checkout_tree`] while letting in-memory test
/// backends inject publication and rollback failures.
pub(super) trait UndoBackend: VcsBackend {
    /// Move the index and work-tree from tree `from` to tree `to`.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the checkout is refused or fails.
    fn checkout_tree(&mut self, from: &str, to: &str) -> Result<(), BackendError>;
}

impl UndoBackend for Writer {
    fn checkout_tree(&mut self, from: &str, to: &str) -> Result<(), BackendError> {
        // Inherent methods take precedence, so this delegates rather than
        // recursing.
        Self::checkout_tree(self, from, to)
    }
}

pub(super) fn undo_backend<B: UndoBackend>(
    backend: &mut B,
    write: bool,
) -> Result<UndoReport, AdminError> {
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

pub(super) fn apply_undo_write<B: UndoBackend>(
    backend: &mut B,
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

pub(super) fn preserve_after_failed_publication<B: UndoBackend>(
    backend: &mut B,
    branch: &str,
    completed: &Completed,
    error: &mut AdminError,
) {
    let read = backend.ref_value(branch);
    if !names(&read, &completed.run.oid) {
        report_recovery(error, &unowned_branch(branch, read), &untouched(completed));
        return;
    }
    let work_tree = restore_working_tree(backend, completed);
    let state = format!("branch {branch} still names run {}", completed.run.oid);
    report_recovery(error, &state, &work_tree);
}

pub(super) fn rollback_published_undo<B: UndoBackend>(
    backend: &mut B,
    branch: &str,
    completed: &Completed,
    error: &mut AdminError,
) {
    let read = backend.ref_value(branch);
    if !names(&read, &completed.backup.oid) {
        report_recovery(error, &unowned_branch(branch, read), &untouched(completed));
        return;
    }
    let restored = match backend.runner() {
        Ok(runner) => backend
            .edit_refs(
                &[RefEdit {
                    name: branch.to_owned(),
                    expected: Some(completed.backup.oid.clone()),
                    new: Some(completed.run.oid.clone()),
                }],
                &runner,
            )
            .map_err(|failure| failure.to_string()),
        Err(failure) => Err(format!("runner unavailable: {failure}")),
    };
    if let Err(failure) = restored {
        let state = format!(
            "cannot restore branch {branch}: {failure}; branch last read as {}",
            completed.backup.oid
        );
        report_recovery(error, &state, &not_moved_back(completed));
        return;
    }
    // Move the working tree back only with the branch: recovery that leaves
    // the ref alone also leaves the backup tree checked out.
    let work_tree = restore_working_tree(backend, completed);
    let state = format!("branch {branch} restored to run {}", completed.run.oid);
    report_recovery(error, &state, &work_tree);
}

/// Return whether a branch read found exactly `oid`.
fn names(read: &Result<Option<String>, BackendError>, oid: &str) -> bool {
    matches!(read, Ok(Some(current)) if current == oid)
}

/// Describe a branch that recovery no longer owns and must leave alone.
fn unowned_branch(branch: &str, read: Result<Option<String>, BackendError>) -> String {
    match read {
        Ok(Some(current)) => {
            format!("branch {branch} now names {current} without confirmed ownership")
        }
        Ok(None) => format!("branch {branch} disappeared"),
        Err(failure) => format!("cannot inspect branch {branch}: {failure}"),
    }
}

/// Append where recovery left the branch and work-tree, then the safe next step.
fn report_recovery(error: &mut AdminError, branch: &str, work_tree: &str) {
    let _ = write!(error.message, "; {branch}; {work_tree}; {RECOVERY_STEP}");
}

/// Move the work-tree back to the run and describe the outcome.
pub(super) fn restore_working_tree<B: UndoBackend>(
    backend: &mut B,
    completed: &Completed,
) -> String {
    // `read-tree` itself refuses tracked or untracked changes, so this call
    // cannot overwrite new user dirt introduced during recovery.
    match backend.checkout_tree(&completed.backup.oid, &completed.run.oid) {
        Ok(()) => format!("working tree restored to run {}", completed.run.oid),
        Err(failure) => format!("cannot restore working tree: {failure}"),
    }
}

#[cfg(test)]
mod tests {
    //! Inject failures into recovery from a failed or rejected undo.

    use super::{
        AdminError, BackupKind, Completed, SlotRef, UndoBackend, preserve_after_failed_publication,
        rollback_published_undo,
    };
    use gitmonger_vcs::write::{
        BackendError, CommitRecord, CommitSpec, Published, RefEdit, RefValue, RepoState, Signature,
        VcsBackend,
    };
    use gitmonger_vcs::{Snapshot, TreeEntry};
    use std::collections::BTreeMap;

    const BRANCH: &str = "refs/heads/main";
    const FAILURE: &str = "branch or working copy changed after undo publication";
    const REJECTED: &str = "branch update rejected";
    const STEP: &str = "keep backup and run refs; inspect branch, HEAD, working copy and `gitmonger backups` before retrying";

    /// The one recovery operation a test makes fail.
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum Fault {
        Inspect,
        Runner,
        Restore,
        Checkout,
    }

    /// In-memory references whose recovery operations can each be failed.
    #[derive(Default)]
    struct RollbackRefs {
        values: BTreeMap<String, String>,
        fault: Option<Fault>,
        edits: Vec<RefEdit>,
        checkouts: Vec<(String, String)>,
    }

    macro_rules! unused_backend_operation {
        ($name:ident(&self $(, $argument:ident: $kind:ty)*) -> $output:ty) => {
            fn $name(&self, $($argument: $kind),*) -> Result<$output, BackendError> {
                $(let _ = $argument;)*
                Err(BackendError::new("test.unexpected", stringify!($name)))
            }
        };
        ($name:ident(&mut self $(, $argument:ident: $kind:ty)*) -> $output:ty) => {
            fn $name(&mut self, $($argument: $kind),*) -> Result<$output, BackendError> {
                $(let _ = $argument;)*
                Err(BackendError::new("test.unexpected", stringify!($name)))
            }
        };
    }

    impl VcsBackend for RollbackRefs {
        unused_backend_operation!(inspect(&self, target: &str, base: &str) -> Snapshot);
        unused_backend_operation!(state(&self) -> RepoState);
        unused_backend_operation!(read_commit(&self, revision: &str) -> CommitRecord);
        unused_backend_operation!(tree_of(&self, revision: &str) -> String);
        unused_backend_operation!(
            build_tree(&mut self, base: &str, target: &str, paths: &[String]) -> String
        );
        unused_backend_operation!(commit(&mut self, spec: &CommitSpec) -> String);
        unused_backend_operation!(
            store_plan(&mut self, parent: &str, text: &str, runner: &Signature) -> String
        );
        unused_backend_operation!(signing_default(&self) -> bool);
        unused_backend_operation!(signature_state(&self, oid: &str) -> char);
        unused_backend_operation!(refs(&self, prefix: &str) -> Vec<RefValue>);
        unused_backend_operation!(published(&self, target: &str, branch: &str) -> Published);
        unused_backend_operation!(read_blob(&self, oid: &str) -> Vec<u8>);
        unused_backend_operation!(read_tree(&self, tree: &str) -> Vec<(String, TreeEntry)>);

        fn runner(&self) -> Result<Signature, BackendError> {
            if self.fault == Some(Fault::Runner) {
                return Err(BackendError::new(
                    "repo.identity",
                    "injected runner failure",
                ));
            }
            Ok(Signature {
                name: "Runner".into(),
                email: "runner@example.test".into(),
                seconds: 1,
                offset: 0,
            })
        }

        fn ref_value(&self, name: &str) -> Result<Option<String>, BackendError> {
            if self.fault == Some(Fault::Inspect) {
                return Err(BackendError::new("repo.refs", "injected inspect failure"));
            }
            Ok(self.values.get(name).cloned())
        }

        fn edit_refs(&mut self, edits: &[RefEdit], _: &Signature) -> Result<(), BackendError> {
            self.edits.extend_from_slice(edits);
            if self.fault == Some(Fault::Restore) {
                return Err(BackendError::new(
                    "repo.ref_commit",
                    "injected restore failure",
                ));
            }
            for edit in edits {
                if self.values.get(&edit.name) != edit.expected.as_ref() {
                    return Err(BackendError::new(
                        "repo.ref_prepare",
                        "expected value differs",
                    ));
                }
            }
            for edit in edits {
                if let Some(new) = &edit.new {
                    self.values.insert(edit.name.clone(), new.clone());
                } else {
                    self.values.remove(&edit.name);
                }
            }
            Ok(())
        }
    }

    impl UndoBackend for RollbackRefs {
        fn checkout_tree(&mut self, from: &str, to: &str) -> Result<(), BackendError> {
            self.checkouts.push((from.to_owned(), to.to_owned()));
            if self.fault == Some(Fault::Checkout) {
                return Err(BackendError::new(
                    "repo.checkout",
                    "injected checkout failure",
                ));
            }
            Ok(())
        }
    }

    /// References as they stand once undo published `backup` over `run`.
    fn published(current: Option<&str>) -> RollbackRefs {
        let mut values = BTreeMap::new();
        if let Some(current) = current {
            values.insert(BRANCH.to_owned(), current.to_owned());
        }
        RollbackRefs {
            values,
            ..RollbackRefs::default()
        }
    }

    fn completed() -> Completed {
        let slot = |kind: BackupKind, name: &str, oid: &str| SlotRef {
            name: name.to_owned(),
            oid: oid.to_owned(),
            branch: "main".to_owned(),
            slot: 1,
            kind,
        };
        Completed {
            backup: slot(BackupKind::Backup, "refs/gitmonger/backup/main/1", "backup"),
            run: slot(BackupKind::Run, "refs/gitmonger/run/main/1", "run"),
        }
    }

    /// Roll back after a failed postcondition and return the amended error.
    fn rollback(backend: &mut RollbackRefs) -> AdminError {
        let mut error = AdminError::repository("repo.undo_postcondition", FAILURE);
        rollback_published_undo(backend, BRANCH, &completed(), &mut error);
        assert_eq!(error.code(), "repo.undo_postcondition");
        error
    }

    /// Recover from a rejected branch update and return the amended error.
    fn preserve(backend: &mut RollbackRefs) -> AdminError {
        let mut error = AdminError::repository("repo.ref_prepare", REJECTED);
        preserve_after_failed_publication(backend, BRANCH, &completed(), &mut error);
        assert_eq!(error.code(), "repo.ref_prepare");
        error
    }

    /// Assert that recovery changed neither the branch nor the working tree.
    fn assert_untouched(backend: &RollbackRefs, branch: Option<&str>) {
        assert_eq!(backend.values.get(BRANCH).map(String::as_str), branch);
        assert_eq!(backend.edits, []);
        assert_eq!(backend.checkouts, []);
    }

    fn restore_edit() -> RefEdit {
        RefEdit {
            name: BRANCH.to_owned(),
            expected: Some("backup".to_owned()),
            new: Some("run".to_owned()),
        }
    }

    fn working_tree_restore() -> Vec<(String, String)> {
        vec![("backup".to_owned(), "run".to_owned())]
    }

    #[test]
    fn rollback_moves_owned_branch_back_to_the_run() {
        let mut backend = published(Some("backup"));
        let error = rollback(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{FAILURE}; branch {BRANCH} restored to run run; working tree restored to run run; {STEP}"
            )
        );
        assert_eq!(backend.values.get(BRANCH).map(String::as_str), Some("run"));
        assert_eq!(backend.edits, vec![restore_edit()]);
        assert_eq!(backend.checkouts, working_tree_restore());
    }

    #[test]
    fn rollback_reports_a_failed_working_tree_restore_after_restoring_the_branch() {
        let mut backend = RollbackRefs {
            fault: Some(Fault::Checkout),
            ..published(Some("backup"))
        };
        let error = rollback(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{FAILURE}; branch {BRANCH} restored to run run; cannot restore working tree: injected checkout failure; {STEP}"
            )
        );
        assert_eq!(backend.values.get(BRANCH).map(String::as_str), Some("run"));
        assert_eq!(backend.edits, vec![restore_edit()]);
        assert_eq!(backend.checkouts, working_tree_restore());
    }

    #[test]
    fn rollback_reports_a_failed_branch_restore() {
        let mut backend = RollbackRefs {
            fault: Some(Fault::Restore),
            ..published(Some("backup"))
        };
        let error = rollback(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{FAILURE}; cannot restore branch {BRANCH}: injected restore failure; branch last read as backup; working tree not moved back from backup backup; {STEP}"
            )
        );
        assert_eq!(
            backend.values.get(BRANCH).map(String::as_str),
            Some("backup")
        );
        assert_eq!(backend.edits, vec![restore_edit()]);
        assert_eq!(backend.checkouts, []);
    }

    #[test]
    fn rollback_reports_an_unavailable_runner() {
        let mut backend = RollbackRefs {
            fault: Some(Fault::Runner),
            ..published(Some("backup"))
        };
        let error = rollback(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{FAILURE}; cannot restore branch {BRANCH}: runner unavailable: injected runner failure; branch last read as backup; working tree not moved back from backup backup; {STEP}"
            )
        );
        assert_eq!(
            backend.values.get(BRANCH).map(String::as_str),
            Some("backup")
        );
        assert_eq!(backend.edits, []);
        assert_eq!(backend.checkouts, []);
    }

    #[test]
    fn rollback_leaves_a_concurrently_moved_branch_untouched() {
        let mut backend = published(Some("external"));
        let error = rollback(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{FAILURE}; branch {BRANCH} now names external without confirmed ownership; ref left untouched; working tree not moved back from backup backup; {STEP}"
            )
        );
        assert_eq!(
            backend.values.get(BRANCH).map(String::as_str),
            Some("external")
        );
        assert_eq!(backend.edits, []);
        assert_eq!(backend.checkouts, []);
    }

    #[test]
    fn rollback_leaves_a_disappeared_branch_untouched() {
        let mut backend = published(None);
        let error = rollback(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{FAILURE}; branch {BRANCH} disappeared; ref left untouched; working tree not moved back from backup backup; {STEP}"
            )
        );
        assert!(backend.values.is_empty());
        assert_eq!(backend.edits, []);
        assert_eq!(backend.checkouts, []);
    }

    #[test]
    fn rollback_reports_an_uninspectable_branch() {
        let mut backend = RollbackRefs {
            fault: Some(Fault::Inspect),
            ..published(Some("backup"))
        };
        let error = rollback(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{FAILURE}; cannot inspect branch {BRANCH}: injected inspect failure; ref left untouched; working tree not moved back from backup backup; {STEP}"
            )
        );
        assert_eq!(
            backend.values.get(BRANCH).map(String::as_str),
            Some("backup")
        );
        assert_eq!(backend.edits, []);
        assert_eq!(backend.checkouts, []);
    }

    #[test]
    fn preserve_restores_the_working_tree_while_the_branch_names_the_run() {
        let mut backend = published(Some("run"));
        let error = preserve(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{REJECTED}; branch {BRANCH} still names run run; working tree restored to run run; {STEP}"
            )
        );
        assert_eq!(backend.values.get(BRANCH).map(String::as_str), Some("run"));
        assert_eq!(backend.edits, []);
        assert_eq!(backend.checkouts, working_tree_restore());
    }

    #[test]
    fn preserve_reports_a_failed_working_tree_restore() {
        let mut backend = RollbackRefs {
            fault: Some(Fault::Checkout),
            ..published(Some("run"))
        };
        let error = preserve(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{REJECTED}; branch {BRANCH} still names run run; cannot restore working tree: injected checkout failure; {STEP}"
            )
        );
        assert_eq!(backend.values.get(BRANCH).map(String::as_str), Some("run"));
        assert_eq!(backend.edits, []);
        assert_eq!(backend.checkouts, working_tree_restore());
    }

    #[test]
    fn preserve_leaves_a_moved_branch_untouched() {
        let mut backend = published(Some("external"));
        let error = preserve(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{REJECTED}; branch {BRANCH} now names external without confirmed ownership; ref left untouched; working tree not moved back from backup backup; {STEP}"
            )
        );
        assert_untouched(&backend, Some("external"));
    }

    #[test]
    fn preserve_leaves_a_disappeared_branch_untouched() {
        let mut backend = published(None);
        let error = preserve(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{REJECTED}; branch {BRANCH} disappeared; ref left untouched; working tree not moved back from backup backup; {STEP}"
            )
        );
        assert_untouched(&backend, None);
    }

    #[test]
    fn preserve_leaves_an_uninspectable_branch_untouched() {
        let mut backend = RollbackRefs {
            fault: Some(Fault::Inspect),
            ..published(Some("run"))
        };
        let error = preserve(&mut backend);
        assert_eq!(
            error.message(),
            format!(
                "{REJECTED}; cannot inspect branch {BRANCH}: injected inspect failure; ref left untouched; working tree not moved back from backup backup; {STEP}"
            )
        );
        assert_untouched(&backend, Some("run"));
    }
}
