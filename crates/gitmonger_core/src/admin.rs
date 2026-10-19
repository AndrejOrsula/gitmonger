//! Guarded administrative operations for replay history.
//!
//! `apply` is the only operation that creates commits.  This module only
//! inspects the backup/run protocol and, for `undo`, moves one existing branch
//! ref after restoring its existing tree in the working copy; `unlock` removes
//! an operation lock whose owner provably exited.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use gitmonger_vcs::write::{
    BackendError, CommitRecord, HunkEdit, RefEdit, Storage, VcsBackend, Writer,
};
use gitmonger_vcs::{OwnerState, inspect_lock, remove_stale_lock};
use serde::Serialize;
use thiserror::Error;

use crate::limits::{
    MAX_DESCENDANT_COMMITS, MAX_DESCENDANT_MESSAGE_BYTES, MAX_DESCENDANT_MESSAGE_TOTAL_BYTES,
    MAX_PROVENANCE_PLAN_BYTES, MAX_PROVENANCE_TREE_BYTES,
};
use crate::util::same_non_signature_headers;
use crate::{Finding, PlanFormat, Severity, check_with_catalog, model};

pub(crate) const BACKUP_PREFIX: &str = "refs/gitmonger/backup/";
pub(crate) const RUN_PREFIX: &str = "refs/gitmonger/run/";
pub(crate) const REPARENT_PREFIX: &str = "refs/gitmonger/reparents/";

/// Error returned by [`undo`], [`backups`] and [`unlock`].
#[derive(Debug, Error)]
#[error("{message}")]
pub struct AdminError {
    code: String,
    status: u8,
    message: String,
    /// Findings collected before the operation failed.
    pub findings: Vec<Finding>,
    /// Administrative report when a write failed after removing some refs.
    pub partial: Option<Box<BackupsReport>>,
}

impl AdminError {
    /// Stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Command exit classification.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.status
    }

    /// Human-readable error detail.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    fn repository(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            status: 5,
            message: message.into(),
            findings: Vec::new(),
            partial: None,
        }
    }

    fn usage(message: impl Into<String>) -> Self {
        Self {
            code: "usage".to_owned(),
            status: 1,
            message: message.into(),
            findings: Vec::new(),
            partial: None,
        }
    }
}

impl From<BackendError> for AdminError {
    fn from(error: BackendError) -> Self {
        Self::repository(error.code().to_owned(), error.to_string())
    }
}

/// Counts for an administrative report.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct AdminSummary {
    /// Number of refs returned by the backup, run, and reparent prefixes.
    pub refs: usize,
    /// Number of refs with a canonical branch/slot shape.
    pub recognized: usize,
    /// Number of complete backup/run slot pairs.
    pub paired: usize,
    /// Number of malformed refs.
    pub malformed: usize,
    /// Number of recognized refs without a pair.
    pub orphaned: usize,
    /// Number of refs selected for a dry-run or write prune.
    pub selected: usize,
    /// Number of refs actually removed.
    pub removed: usize,
}

/// Result of the guarded undo operation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct UndoReport {
    /// Findings about unrelated malformed or orphaned administrative refs.
    pub findings: Vec<Finding>,
    /// Administrative counts.
    pub summary: AdminSummary,
    /// Full current branch ref.
    pub branch: String,
    /// Run commit before undo.
    pub from: String,
    /// Backup commit selected for restoration.
    pub to: String,
    /// Selected backup ref.
    pub backup_ref: String,
    /// Selected completed run ref.
    pub run_ref: String,
    /// Whether checkout and branch publication were performed.
    pub applied: bool,
}

/// The kind of an administrative ref.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BackupKind {
    /// A ref preserving the source commit.
    Backup,
    /// A ref naming the current result of a replay run.
    Run,
    /// A receipt proving a reparented replay.
    Reparent,
}

/// One recognized backup or run ref.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BackupRef {
    /// Full ref name.
    pub name: String,
    /// Referenced commit object id.
    pub oid: String,
    /// Short branch name, preserving slash components.
    pub branch: String,
    /// Canonical numeric administrative slot.
    pub slot: u64,
    /// Whether this is a backup or run ref.
    pub kind: BackupKind,
}

/// Result of listing and optionally pruning administrative refs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BackupsReport {
    /// Recognized refs, sorted by full name.
    pub refs: Vec<BackupRef>,
    /// Findings for malformed, orphaned, or unreadable refs.
    pub findings: Vec<Finding>,
    /// Administrative counts.
    pub summary: AdminSummary,
    /// Refs selected for removal.  This is populated for a prune dry run.
    pub selected: Vec<String>,
    /// Refs actually removed.
    pub removed: Vec<String>,
    /// Whether selected refs were removed.
    pub applied: bool,
}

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

/// Recorded owner of an operation lock, as reported by [`unlock`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct LockOwnerReport {
    /// Process ID of the owner.
    pub pid: u32,
    /// Process start time in clock ticks since boot, when recorded.
    pub start_ticks: Option<u64>,
    /// Kernel boot ID of the owner's host, when recorded.
    pub boot_id: Option<String>,
    /// Host name of the owner, when recorded.
    pub host: Option<String>,
}

/// Result of inspecting, and optionally removing, the operation lock.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct UnlockReport {
    /// Path of the operation lock file.
    pub path: String,
    /// Whether a lock file was present.
    pub held: bool,
    /// Recorded owner; `null` when no lock is held or the lock records none.
    pub owner: Option<LockOwnerReport>,
    /// `running`, `exited` or `unknown`; `null` when no lock is held.
    pub owner_state: Option<&'static str>,
    /// How the owner state was established, when a lock is held.
    pub reason: Option<String>,
    /// Whether `--apply` may remove the lock: only a provably exited owner's.
    pub removable: bool,
    /// Whether the lock file was removed.
    pub applied: bool,
}

/// Inspect the repository operation lock and, with `write`, remove it when
/// its recorded owner provably exited.
///
/// The preview reads the lock file only. A write refuses to remove a lock
/// whose owner still runs, whose liveness cannot be established (another
/// host, an older release's empty lock file, a platform without process
/// start times), or that changed since it was read.
///
/// # Errors
///
/// Returns a repository error when the repository cannot be opened, or
/// `repo.gate_lock` when the lock cannot be read or a requested removal is
/// refused or fails.
pub fn unlock(repository: &Path, write: bool) -> Result<UnlockReport, AdminError> {
    let backend = Writer::open(repository, Storage::Memory).map_err(AdminError::from)?;
    let path = backend.operation_lock_path();
    let common_dir = path
        .parent()
        .ok_or_else(|| AdminError::repository("repo.gate_lock", "lock path has no parent"))?;
    let Some(inspection) = inspect_lock(common_dir).map_err(AdminError::from)? else {
        return Ok(UnlockReport {
            path: path.display().to_string(),
            held: false,
            owner: None,
            owner_state: None,
            reason: None,
            removable: false,
            applied: false,
        });
    };
    let (owner_state, reason, removable) = match &inspection.state {
        OwnerState::Running => (
            "running",
            "the owner process is still running".to_owned(),
            false,
        ),
        OwnerState::Exited(reason) => ("exited", reason.clone(), true),
        OwnerState::Unknown(reason) => ("unknown", reason.clone(), false),
    };
    if write {
        remove_stale_lock(&inspection).map_err(AdminError::from)?;
    }
    Ok(UnlockReport {
        path: inspection.path.display().to_string(),
        held: true,
        owner: inspection.owner.as_ref().map(|owner| LockOwnerReport {
            pid: owner.pid,
            start_ticks: owner.start_ticks,
            boot_id: owner.boot_id.clone(),
            host: owner.host.clone(),
        }),
        owner_state: Some(owner_state),
        reason: Some(reason),
        removable,
        applied: write,
    })
}

#[derive(Clone, Debug)]
struct SlotRef {
    name: String,
    oid: String,
    branch: String,
    slot: u64,
    kind: BackupKind,
}

impl SlotRef {
    fn report(&self) -> BackupRef {
        BackupRef {
            name: self.name.clone(),
            oid: self.oid.clone(),
            branch: self.branch.clone(),
            slot: self.slot,
            kind: self.kind,
        }
    }
}

#[derive(Debug)]
struct Inventory {
    all_refs: usize,
    malformed: usize,
    entries: Vec<SlotRef>,
    findings: Vec<Finding>,
}

#[derive(Debug)]
struct Completed {
    backup: SlotRef,
    run: SlotRef,
}

fn backups_backend<B: VcsBackend>(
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

fn undo_backend(backend: &mut Writer, write: bool) -> Result<UndoReport, AdminError> {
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
    let short = short_branch(&branch)?;
    let inventory = inventory(backend)?;
    let mut findings = inventory.findings.clone();
    let _valid = valid_targets(backend, &inventory.entries, &mut findings);
    let groups = group_slots(&inventory.entries);
    append_orphan_findings(&groups, &mut findings);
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

    let summary = summary_for_inventory(&inventory, &groups);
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

fn find_completed<B: VcsBackend>(
    backend: &B,
    groups: &BTreeMap<SlotKey, Vec<&SlotRef>>,
    branch: &str,
    findings: &mut Vec<Finding>,
) -> Result<Completed, AdminError> {
    for members in groups_for_branch(groups, branch) {
        let Some((backup, run)) = pair(members) else {
            continue;
        };
        let receipt = members
            .iter()
            .copied()
            .find(|entry| entry.kind == BackupKind::Reparent);
        match completed(backend, backup, run, receipt) {
            Ok(completed) => return Ok(completed),
            Err(detail) => findings.push(finding(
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

fn apply_undo_write(
    backend: &mut Writer,
    report: &mut UndoReport,
    completed: &Completed,
) -> Result<(), AdminError> {
    let runner = backend
        .runner()
        .map_err(|error| with_findings(AdminError::from(error), &report.findings))?;
    let checkout_result = backend.checkout_tree(&completed.run.oid, &completed.backup.oid);
    if let Err(error) = checkout_result {
        return Err(with_findings(AdminError::from(error), &report.findings));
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
        let mut admin_error = with_findings(AdminError::from(error), &report.findings);
        preserve_after_failed_publication(backend, &report.branch, completed, &mut admin_error);
        return Err(admin_error);
    }
    let after = match backend.state() {
        Ok(state) => state,
        Err(error) => {
            let mut admin_error = with_findings(AdminError::from(error), &report.findings);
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

fn preserve_after_failed_publication(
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

fn rollback_published_undo(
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

fn restore_working_tree(backend: &mut Writer, completed: &Completed, error: &mut AdminError) {
    // `read-tree` itself refuses tracked or untracked changes, so this call
    // cannot overwrite new user dirt introduced during recovery.
    if let Err(failure) = backend.checkout_tree(&completed.backup.oid, &completed.run.oid) {
        let _ = write!(error.message, "; cannot restore working tree: {failure}");
    }
}

fn completed<B: VcsBackend>(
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

fn completed_reparent<B: VcsBackend>(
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

fn read_plan_from_tree<B: VcsBackend>(backend: &B, tree_oid: &str) -> Result<crate::Plan, String> {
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

fn checked_record_bytes(record: &CommitRecord) -> Result<usize, String> {
    crate::resource::record_bytes(record)
}

fn source_suffix<B: VcsBackend>(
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

fn run_records<B: VcsBackend>(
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

fn verify_rewritten_suffix<B: VcsBackend>(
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

fn verify_run_chain<B: VcsBackend>(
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

fn verify_hunk_edit<B: VcsBackend>(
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

fn commit_message(unit: &crate::Unit) -> String {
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

fn reaches<B: VcsBackend>(backend: &B, start: &str, target: &str) -> Result<bool, String> {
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

fn inventory<B: VcsBackend>(backend: &B) -> Result<Inventory, AdminError> {
    let mut refs = Vec::new();
    for prefix in [BACKUP_PREFIX, RUN_PREFIX, REPARENT_PREFIX] {
        refs.extend(crate::resource::gitmonger_refs(backend, prefix).map_err(AdminError::from)?);
    }
    refs.sort_by(|left, right| left.name.cmp(&right.name));

    let mut entries = Vec::new();
    let mut findings = Vec::new();
    let mut malformed = 0usize;
    for reference in &refs {
        let (prefix, kind) = if reference.name.starts_with(BACKUP_PREFIX) {
            (BACKUP_PREFIX, BackupKind::Backup)
        } else if reference.name.starts_with(RUN_PREFIX) {
            (RUN_PREFIX, BackupKind::Run)
        } else if reference.name.starts_with(REPARENT_PREFIX) {
            (REPARENT_PREFIX, BackupKind::Reparent)
        } else {
            continue;
        };
        match parse_slot_ref(&reference.name, reference.oid.clone(), prefix, kind) {
            Ok(entry) => entries.push(entry),
            Err(detail) => {
                malformed = malformed.saturating_add(1);
                findings.push(finding(
                    "admin.malformed_ref",
                    format!(
                        "ignoring malformed administrative ref `{}`: {detail}",
                        reference.name
                    ),
                ));
            }
        }
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(Inventory {
        all_refs: refs.len(),
        malformed,
        entries,
        findings,
    })
}

fn parse_slot_ref(
    name: &str,
    oid: String,
    prefix: &str,
    kind: BackupKind,
) -> Result<SlotRef, String> {
    let tail = name
        .strip_prefix(prefix)
        .ok_or_else(|| "ref has the wrong administrative prefix".to_owned())?;
    let (branch, slot_text) = tail
        .rsplit_once('/')
        .ok_or_else(|| "ref must contain a branch and numeric slot".to_owned())?;
    if branch.is_empty() || slot_text.is_empty() {
        return Err("branch and slot must be non-empty".to_owned());
    }
    if !valid_short_branch(branch) {
        return Err("branch component is not a canonical short branch".to_owned());
    }
    let slot = slot_text
        .parse::<u64>()
        .map_err(|_| "slot is not an unsigned decimal number".to_owned())?;
    if slot.to_string() != slot_text {
        return Err("slot is not in canonical decimal form".to_owned());
    }
    Ok(SlotRef {
        name: name.to_owned(),
        oid,
        branch: branch.to_owned(),
        slot,
        kind,
    })
}

fn valid_targets<B: VcsBackend>(
    backend: &B,
    entries: &[SlotRef],
    findings: &mut Vec<Finding>,
) -> BTreeSet<String> {
    let mut valid = BTreeSet::new();
    for entry in entries {
        if backend.read_commit(&entry.oid).is_ok() {
            valid.insert(entry.name.clone());
        } else {
            findings.push(finding(
                "admin.invalid_ref_target",
                format!(
                    "recognized {} ref `{}` does not point to a readable commit",
                    kind_name(entry.kind),
                    entry.name
                ),
            ));
        }
    }
    valid
}

type SlotKey = (String, u64);

fn group_slots(entries: &[SlotRef]) -> BTreeMap<SlotKey, Vec<&SlotRef>> {
    let mut groups: BTreeMap<SlotKey, Vec<&SlotRef>> = BTreeMap::new();
    for entry in entries {
        groups
            .entry((entry.branch.clone(), entry.slot))
            .or_default()
            .push(entry);
    }
    groups
}

fn groups_for_branch<'a>(
    groups: &'a BTreeMap<SlotKey, Vec<&'a SlotRef>>,
    branch: &str,
) -> Vec<&'a Vec<&'a SlotRef>> {
    let mut result = groups
        .iter()
        .filter(|((name, _), _)| name == branch)
        .map(|(_, members)| members)
        .collect::<Vec<_>>();
    result.sort_by(|left, right| {
        let left_slot = left.first().map_or(0, |entry| entry.slot);
        let right_slot = right.first().map_or(0, |entry| entry.slot);
        right_slot.cmp(&left_slot)
    });
    result
}

fn pair<'a>(members: &'a [&'a SlotRef]) -> Option<(&'a SlotRef, &'a SlotRef)> {
    let backup = members
        .iter()
        .copied()
        .find(|entry| entry.kind == BackupKind::Backup);
    let run = members
        .iter()
        .copied()
        .find(|entry| entry.kind == BackupKind::Run);
    backup.zip(run)
}

fn is_pair(members: &[&SlotRef]) -> bool {
    pair(members).is_some()
}

fn select_prune(
    groups: &BTreeMap<SlotKey, Vec<&SlotRef>>,
    keep: usize,
    valid: &BTreeSet<String>,
) -> Vec<String> {
    let mut by_branch: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    for key in groups.keys() {
        by_branch.entry(key.0.as_str()).or_default().push(key.1);
    }
    for slots in by_branch.values_mut() {
        slots.sort_unstable_by(|left, right| right.cmp(left));
        slots.dedup();
    }
    let retained = by_branch
        .iter()
        .flat_map(|(branch, slots)| slots.iter().take(keep).map(|slot| (*branch, *slot)))
        .collect::<BTreeSet<_>>();
    let mut selected = Vec::new();
    for ((branch, slot), members) in groups {
        if retained.contains(&(branch.as_str(), *slot)) {
            continue;
        }
        let paired = is_pair(members);
        for entry in members {
            // A backup-only orphan is retained for diagnosis.  A run-only
            // object is a failed build result and can be pruned once its
            // object is proven readable; malformed refs never reach here.
            let safe = (paired || matches!(entry.kind, BackupKind::Run | BackupKind::Reparent))
                && valid.contains(&entry.name);
            if safe {
                selected.push(entry.name.clone());
            }
        }
    }
    selected.sort();
    selected
}

fn selected_ref_index(selected: &[String]) -> Result<HashSet<&str>, AdminError> {
    let mut index = HashSet::new();
    index.try_reserve(selected.len()).map_err(|error| {
        AdminError::repository(
            "repo.resources",
            format!("could not index selected administrative refs: {error}"),
        )
    })?;
    index.extend(selected.iter().map(String::as_str));
    Ok(index)
}

fn append_orphan_findings(groups: &BTreeMap<SlotKey, Vec<&SlotRef>>, findings: &mut Vec<Finding>) {
    for (key, members) in groups {
        if !is_pair(members) {
            findings.push(finding(
                "admin.orphan_ref",
                format!("slot {}/{} has no matching backup/run ref", key.0, key.1),
            ));
        }
    }
}

/// Refs in slots that lack a backup/run pair, saturating at `usize::MAX`.
fn orphan_count(groups: &BTreeMap<SlotKey, Vec<&SlotRef>>) -> usize {
    groups
        .values()
        .filter(|members| !is_pair(members))
        .fold(0usize, |count, members| count.saturating_add(members.len()))
}

fn summary_for_inventory(
    inventory: &Inventory,
    groups: &BTreeMap<SlotKey, Vec<&SlotRef>>,
) -> AdminSummary {
    let paired = groups.values().filter(|members| is_pair(members)).count();
    let orphaned = orphan_count(groups);
    AdminSummary {
        refs: inventory.all_refs,
        recognized: inventory.entries.len(),
        paired,
        malformed: inventory.malformed,
        orphaned,
        selected: 0,
        removed: 0,
    }
}

fn short_branch(branch: &str) -> Result<&str, AdminError> {
    let short = branch.strip_prefix("refs/heads/").ok_or_else(|| {
        AdminError::repository("repo.detached", "HEAD does not name a local branch")
    })?;
    if !valid_short_branch(short) {
        return Err(AdminError::repository(
            "repo.branch",
            "current branch is not a canonical local branch",
        ));
    }
    Ok(short)
}

fn valid_short_branch(branch: &str) -> bool {
    if branch.is_empty()
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.contains("//")
        || branch.contains("..")
        || branch.contains("@{")
    {
        return false;
    }
    if branch.bytes().any(|byte| {
        byte.is_ascii_control()
            || matches!(byte, b' ' | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
    }) {
        return false;
    }
    branch.split('/').all(|component| {
        !component.starts_with('.')
            && !component.ends_with('.')
            && !component
                .rsplit_once('.')
                .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("lock"))
    })
}

fn kind_name(kind: BackupKind) -> &'static str {
    match kind {
        BackupKind::Backup => "backup",
        BackupKind::Run => "run",
        BackupKind::Reparent => "reparent",
    }
}

fn finding(code: &str, message: impl Into<String>) -> Finding {
    Finding {
        code: code.to_owned(),
        severity: Severity::Warn,
        path: None,
        unit: None,
        message: message.into(),
    }
}

fn with_findings(mut error: AdminError, findings: &[Finding]) -> AdminError {
    error.findings = findings.to_vec();
    error
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::error::Error as StdError;

    use gitmonger_fixtures::blob_fixture;
    use gitmonger_vcs::{
        BackendError, CommitRecord, CommitSpec, HunkEdit, Published, RefEdit, RefValue, RepoState,
        SignMode, Signature, Snapshot, Storage, TreeEntry, VcsBackend, Writer,
    };

    use super::{
        BackupKind, SlotRef, append_orphan_findings, group_slots, orphan_count, parse_slot_ref,
        selected_ref_index,
    };
    use crate::limits::MAX_PROVENANCE_COMMITS;
    use crate::{ApplyOptions, PlanFormat, Severity, apply, model};

    type BackendResult<T> = std::result::Result<T, BackendError>;

    struct PruneBackend {
        writer: Writer,
        edits: usize,
        reject_unbounded: bool,
        reject_bounded: bool,
        bounded_limit: Cell<usize>,
        record_overrides: BTreeMap<String, CommitRecord>,
    }

    impl VcsBackend for PruneBackend {
        fn inspect(&self, target: &str, base: &str) -> BackendResult<Snapshot> {
            self.writer.inspect(target, base)
        }

        fn state(&self) -> BackendResult<RepoState> {
            self.writer.state()
        }

        fn read_commit(&self, revision: &str) -> BackendResult<CommitRecord> {
            if let Some(record) = self.record_overrides.get(revision) {
                return Ok(record.clone());
            }
            self.writer.read_commit(revision)
        }

        fn tree_of(&self, revision: &str) -> BackendResult<String> {
            self.writer.tree_of(revision)
        }

        fn build_tree(
            &mut self,
            base_tree: &str,
            target_tree: &str,
            paths: &[String],
        ) -> BackendResult<String> {
            self.writer.build_tree(base_tree, target_tree, paths)
        }

        fn commit(&mut self, spec: &CommitSpec) -> BackendResult<String> {
            self.writer.commit(spec)
        }

        fn store_plan(
            &mut self,
            parent: &str,
            text: &str,
            committer: &Signature,
        ) -> BackendResult<String> {
            self.writer.store_plan(parent, text, committer)
        }

        fn runner(&self) -> BackendResult<Signature> {
            self.writer.runner()
        }

        fn signing_default(&self) -> BackendResult<bool> {
            self.writer.signing_default()
        }

        fn signature_state(&self, oid: &str) -> BackendResult<char> {
            self.writer.signature_state(oid)
        }

        fn ref_value(&self, name: &str) -> BackendResult<Option<String>> {
            self.writer.ref_value(name)
        }

        fn refs(&self, prefix: &str) -> BackendResult<Vec<RefValue>> {
            self.writer.refs(prefix)
        }

        fn edit_refs(&mut self, edits: &[RefEdit], committer: &Signature) -> BackendResult<()> {
            if self.edits > 0 {
                return Err(BackendError::new(
                    "repo.injected",
                    "injected prune reference failure",
                ));
            }
            self.edits += 1;
            self.writer.edit_refs(edits, committer)
        }

        fn published(&self, target: &str, branch: &str) -> BackendResult<Published> {
            self.writer.published(target, branch)
        }

        fn read_blob(&self, oid: &str) -> BackendResult<Vec<u8>> {
            if self.reject_unbounded {
                return Err(BackendError::new(
                    "repo.resources",
                    "unbounded blob read rejected by test backend",
                ));
            }
            self.writer.read_blob(oid)
        }

        fn read_blob_bounded(&self, oid: &str, limit: usize) -> BackendResult<Vec<u8>> {
            self.bounded_limit.set(limit);
            if self.reject_bounded {
                return Err(BackendError::new(
                    "repo.resources",
                    "bounded provenance read rejected by test backend",
                ));
            }
            self.writer.read_blob_bounded(oid, limit)
        }

        fn read_tree(&self, tree: &str) -> BackendResult<Vec<(String, TreeEntry)>> {
            if self.reject_unbounded {
                return Err(BackendError::new(
                    "repo.resources",
                    "unbounded tree read rejected by test backend",
                ));
            }
            self.writer.read_tree(tree)
        }

        fn read_tree_bounded(
            &self,
            tree: &str,
            limit: usize,
        ) -> BackendResult<Vec<(String, TreeEntry)>> {
            if limit != 16 * 1024 * 1024 {
                return Err(BackendError::new(
                    "repo.resources",
                    "unexpected provenance tree limit",
                ));
            }
            self.writer.read_tree_bounded(tree, limit)
        }
    }

    #[test]
    fn orphan_findings_and_count_cover_every_unpaired_slot() {
        let slot = |branch: &str, slot, kind| SlotRef {
            name: format!("refs/gitmonger/{kind:?}/{branch}/{slot}"),
            oid: "abc".to_owned(),
            branch: branch.to_owned(),
            slot,
            kind,
        };
        let entries = [
            slot("topic", 3, BackupKind::Reparent),
            slot("main", 1, BackupKind::Backup),
            slot("main", 2, BackupKind::Backup),
            slot("main", 1, BackupKind::Run),
            slot("topic", 3, BackupKind::Run),
        ];
        let groups = group_slots(&entries);
        let mut findings = Vec::new();
        append_orphan_findings(&groups, &mut findings);
        assert_eq!(orphan_count(&groups), 3);
        let messages = findings
            .iter()
            .map(|finding| {
                assert_eq!(finding.code, "admin.orphan_ref");
                assert_eq!(finding.severity, Severity::Warn);
                finding.message.as_str()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            [
                "slot main/2 has no matching backup/run ref",
                "slot topic/3 has no matching backup/run ref",
            ]
        );
        assert_eq!(orphan_count(&group_slots(&entries[1..2])), 1);
        assert_eq!(orphan_count(&group_slots(&[])), 0);
    }

    #[test]
    fn parses_slash_branches_and_canonical_slots() {
        let parsed = parse_slot_ref(
            "refs/gitmonger/backup/feature/topic/42",
            "abc".to_owned(),
            "refs/gitmonger/backup/",
            BackupKind::Backup,
        )
        .expect("canonical ref");
        assert_eq!(parsed.branch, "feature/topic");
        assert_eq!(parsed.slot, 42);
        assert!(
            parse_slot_ref(
                "refs/gitmonger/backup/feature/topic/042",
                "abc".to_owned(),
                "refs/gitmonger/backup/",
                BackupKind::Backup,
            )
            .is_err()
        );
    }

    #[test]
    fn selected_ref_index_handles_all_administrative_prefix_caps() {
        let selected = (0..MAX_PROVENANCE_COMMITS * 3)
            .map(|index| format!("refs/gitmonger/backup/topic/{index}"))
            .collect::<Vec<_>>();
        let index = selected_ref_index(&selected).expect("bounded selected refs");

        assert_eq!(index.len(), MAX_PROVENANCE_COMMITS * 3);
        assert!(index.contains("refs/gitmonger/backup/topic/0"));
        let last = format!(
            "refs/gitmonger/backup/topic/{}",
            MAX_PROVENANCE_COMMITS * 3 - 1
        );
        assert!(index.contains(last.as_str()));
        assert!(!index.contains("refs/gitmonger/backup/topic/not-selected"));
    }

    #[test]
    fn prune_dry_run_reports_selection_without_removing_refs() -> Result {
        let fixture = blob_fixture()?;
        let repository = fixture.fixture().repository();
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )?;

        let listed = super::backups(repository.path(), false, 3, false)?;
        if listed.refs.len() != 2 || !listed.selected.is_empty() || !listed.removed.is_empty() {
            return Err("list operation changed or omitted refs".into());
        }

        let planned = super::backups(repository.path(), true, 0, false)?;
        if planned.selected.len() != 2 || !planned.removed.is_empty() || planned.applied {
            return Err("prune preview did not report planned removals".into());
        }
        if super::backups(repository.path(), false, 3, false)?
            .refs
            .len()
            != 2
        {
            return Err("prune preview removed refs".into());
        }
        Ok(())
    }

    #[test]
    fn prune_apply_removes_selected_refs() -> Result {
        let fixture = blob_fixture()?;
        let repository = fixture.fixture().repository();
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )?;

        let report = super::backups(repository.path(), true, 0, true)?;
        if !report.applied || report.selected.len() != 2 || report.removed.len() != 2 {
            return Err("prune apply did not remove the selected refs".into());
        }
        if !super::backups(repository.path(), false, 3, false)?
            .refs
            .is_empty()
        {
            return Err("prune apply left administrative refs".into());
        }
        Ok(())
    }

    #[test]
    fn prune_partial_error_reports_removed_refs() -> Result {
        let fixture = blob_fixture()?;
        let repository = fixture.fixture().repository();
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )?;

        let writer = Writer::open(repository.path(), Storage::Persistent)?;
        let mut backend = PruneBackend {
            writer,
            edits: 0,
            reject_unbounded: false,
            reject_bounded: false,
            bounded_limit: Cell::new(0),
            record_overrides: BTreeMap::new(),
        };
        let Err(error) = super::backups_backend(&mut backend, true, 0, true) else {
            return Err("injected prune failure unexpectedly succeeded".into());
        };
        if error.code() != "repo.injected" {
            return Err(format!("unexpected error code: {}", error.code()).into());
        }
        let partial = error
            .partial
            .as_ref()
            .ok_or("partial prune report was not retained")?;
        if partial.selected.len() != 2 || partial.removed.len() != 1 || !partial.applied {
            return Err("partial prune report lost cleanup state".into());
        }
        let removed = partial
            .removed
            .first()
            .ok_or("partial prune omitted removed ref")?
            .clone();
        if !error.message().contains(&removed) {
            return Err("partial prune error omitted removed ref".into());
        }
        let remaining = backend.writer.refs(super::BACKUP_PREFIX)?.len()
            + backend.writer.refs(super::RUN_PREFIX)?.len();
        if remaining != 1 {
            return Err("partial prune did not preserve the unprocessed ref".into());
        }
        Ok(())
    }

    #[test]
    fn completed_run_uses_bounded_provenance_reads() -> Result {
        let fixture = blob_fixture()?;
        let repository = fixture.fixture().repository();
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        let applied = apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )?;
        let backup_name = applied.backup_ref.clone().ok_or("missing backup ref")?;
        let run_name = applied.run_ref.clone().ok_or("missing run ref")?;
        let writer = Writer::open(repository.path(), Storage::Persistent)?;
        let backup_oid = writer
            .ref_value(&backup_name)?
            .ok_or("missing backup object")?;
        let run_oid = writer.ref_value(&run_name)?.ok_or("missing run object")?;
        let backup = super::parse_slot_ref(
            &backup_name,
            backup_oid,
            super::BACKUP_PREFIX,
            BackupKind::Backup,
        )
        .map_err(std::io::Error::other)?;
        let run = super::parse_slot_ref(&run_name, run_oid, super::RUN_PREFIX, BackupKind::Run)
            .map_err(std::io::Error::other)?;
        let provenance_oid = writer
            .ref_value(&format!("refs/gitmonger/plans/{}", applied.source))?
            .ok_or("missing plan ref")?;
        let provenance_tree = writer.tree_of(&provenance_oid)?;
        let backend = PruneBackend {
            writer,
            edits: 0,
            reject_unbounded: true,
            reject_bounded: true,
            bounded_limit: Cell::new(0),
            record_overrides: BTreeMap::new(),
        };
        let Err(error) = super::completed(&backend, &backup, &run, None) else {
            return Err("oversized provenance read unexpectedly succeeded".into());
        };
        if !error.contains("bounded provenance read rejected") {
            return Err("bounded provenance error detail was lost".into());
        }
        if backend.bounded_limit.get() != super::MAX_PROVENANCE_PLAN_BYTES {
            return Err("bounded provenance limit was not propagated".into());
        }
        let Err(error) = super::read_plan_from_tree(&backend, &provenance_tree) else {
            return Err("oversized reparent provenance unexpectedly succeeded".into());
        };
        if !error.contains("bounded provenance read rejected") {
            return Err("reparent provenance bypassed the bounded tree/blob seam".into());
        }
        Ok(())
    }

    #[test]
    fn hunk_validation_uses_bounded_blob_reads() -> Result<()> {
        let repository = gitmonger_fixtures::GitRepository::new()?;
        repository.write_file("src/lib.rs", b"old\n")?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        repository.write_file("src/lib.rs", b"new\n")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_001)?;

        let writer = Writer::open(repository.path(), Storage::Memory)?;
        let snapshot = writer.inspect(&target, &base)?;
        let change = snapshot
            .changes
            .iter()
            .find(|change| change.path == "src/lib.rs")
            .ok_or("missing hunk path")?;
        let after = change.after.clone().ok_or("hunk path was deleted")?;
        let record = writer.read_commit(&target)?;
        let edit = HunkEdit {
            path: "src/lib.rs".to_owned(),
            mode: after.mode,
            bytes: Some(b"new\n".to_vec()),
        };
        let backend = PruneBackend {
            writer,
            edits: 0,
            reject_unbounded: true,
            reject_bounded: false,
            bounded_limit: Cell::new(0),
            record_overrides: BTreeMap::new(),
        };
        super::verify_hunk_edit(&backend, &record, &edit, &snapshot.changes)?;
        if backend.bounded_limit.get() != b"new\n".len() {
            return Err("bounded hunk read limit was not propagated".into());
        }
        Ok(())
    }

    #[test]
    fn undo_preview_then_apply_restores_the_source_head() -> Result {
        let fixture = blob_fixture()?;
        let repository = fixture.fixture().repository();
        let target = repository.head_oid()?;
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        let applied = apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )?;

        let preview = super::undo(repository.path(), false)?;
        if preview.from != applied.head || preview.to != target || preview.applied {
            return Err("undo preview selected the wrong slot".into());
        }
        if repository.head_oid()? != applied.head {
            return Err("undo preview moved the branch".into());
        }

        let restored = super::undo(repository.path(), true)?;
        if !restored.applied || restored.to != target || repository.head_oid()? != target {
            return Err("undo did not restore the source head".into());
        }
        if !repository.git(&["status", "--porcelain"])?.is_empty() {
            return Err("undo left the working copy dirty".into());
        }
        Ok(())
    }

    #[test]
    fn undo_refuses_dirty_working_copy_before_any_write() -> Result {
        let fixture = blob_fixture()?;
        let repository = fixture.fixture().repository();
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        let applied = apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )?;
        repository.write_file("changed.txt", b"user dirt\n")?;

        let Err(error) = super::undo(repository.path(), true) else {
            return Err("dirty undo unexpectedly succeeded".into());
        };
        if error.code() != "repo.dirty" {
            return Err(format!("unexpected error code: {}", error.code()).into());
        }
        if repository.head_oid()? != applied.head {
            return Err("dirty undo moved the branch".into());
        }
        Ok(())
    }

    #[test]
    fn undo_refuses_run_only_failed_slot() -> Result {
        let fixture = blob_fixture()?;
        let repository = fixture.fixture().repository();
        let original = repository.head_oid()?;
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        let applied = apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )?;
        let backup_ref = applied
            .backup_ref
            .ok_or("apply did not publish backup ref")?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let runner = writer.runner()?;
        writer.edit_refs(
            &[RefEdit {
                name: backup_ref,
                expected: Some(original),
                new: None,
            }],
            &runner,
        )?;

        let Err(error) = super::undo(repository.path(), true) else {
            return Err("undo unexpectedly accepted a run-only slot".into());
        };
        if error.code() != "repo.undo_no_completed_backup" {
            return Err(format!("unexpected error code: {}", error.code()).into());
        }
        if repository.head_oid()? != applied.head {
            return Err("failed-slot guard moved the branch".into());
        }
        Ok(())
    }

    #[test]
    fn undo_refuses_backup_only_missing_run() -> Result {
        let fixture = blob_fixture()?;
        let repository = fixture.fixture().repository();
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        let applied = apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )?;
        let run_ref = applied.run_ref.ok_or("apply did not publish run ref")?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let runner = writer.runner()?;
        writer.edit_refs(
            &[RefEdit {
                name: run_ref,
                expected: Some(applied.head.clone()),
                new: None,
            }],
            &runner,
        )?;

        let Err(error) = super::undo(repository.path(), true) else {
            return Err("undo unexpectedly accepted a backup-only slot".into());
        };
        if error.code() != "repo.undo_no_completed_backup" {
            return Err(format!("unexpected error code: {}", error.code()).into());
        }
        if repository.head_oid()? != applied.head {
            return Err("missing-run guard changed the branch".into());
        }
        Ok(())
    }

    #[test]
    fn undo_refuses_when_branch_moved_since_run() -> Result {
        let fixture = blob_fixture()?;
        let repository = fixture.fixture().repository();
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        let applied = apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let branch = writer
            .state()?
            .branch
            .ok_or("apply left repository detached")?;
        let runner = writer.runner()?;
        writer.edit_refs(
            &[RefEdit {
                name: branch,
                expected: Some(applied.head.clone()),
                new: Some(applied.source.clone()),
            }],
            &runner,
        )?;

        let Err(error) = super::undo(repository.path(), true) else {
            return Err("undo unexpectedly accepted a moved branch".into());
        };
        if error.code() != "repo.undo_stale" {
            return Err(format!("unexpected error code: {}", error.code()).into());
        }
        if repository.head_oid()? != applied.source {
            return Err("stale undo changed the moved branch".into());
        }
        Ok(())
    }

    #[test]
    fn run_records_accepts_expected_count_above_descendant_limit() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
        let source = backend.read_commit("HEAD").expect("source");
        let mut head = source.oid.clone();
        for index in 0..=4096 {
            head = backend
                .commit(&CommitSpec {
                    tree: source.tree.clone(),
                    parents: vec![head],
                    author: source.author.clone(),
                    committer: source.committer.clone(),
                    message: format!("run {index}\n"),
                    extra_headers: Vec::new(),
                    sign: SignMode::Off,
                })
                .expect("commit");
        }

        let records =
            super::run_records(&backend, &head, &source.oid, 4097).expect("4097-commit run");
        assert_eq!(records.len(), 4097);
        assert!(super::run_records(&backend, &head, &source.oid, 4096).is_err());
    }

    #[test]
    fn streamed_record_walks_reject_oversized_metadata_before_retaining_records() -> Result {
        let fixture = blob_fixture()?;
        let repository = fixture.fixture().repository();
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        let source = writer.read_commit("HEAD")?;
        let target = source
            .parents
            .first()
            .ok_or("fixture HEAD has no parent")?
            .clone();
        let normal = PruneBackend {
            writer: Writer::open(repository.path(), Storage::Memory)?,
            edits: 0,
            reject_unbounded: false,
            reject_bounded: false,
            bounded_limit: Cell::new(0),
            record_overrides: BTreeMap::new(),
        };
        let source_oids: Vec<String> = super::source_suffix(&normal, &target, &source.oid)?;
        if source_oids != vec![source.oid.clone()] {
            return Err("source suffix did not retain only commit identifiers".into());
        }

        let mut oversized = source.clone();
        oversized.extra_headers = vec![("x-review".to_owned(), vec![b'x'; 16 * 1024 * 1024])];
        let mut record_overrides = BTreeMap::new();
        record_overrides.insert(source.oid.clone(), oversized);
        let backend = PruneBackend {
            writer,
            edits: 0,
            reject_unbounded: false,
            reject_bounded: false,
            bounded_limit: Cell::new(0),
            record_overrides,
        };
        let Err(source_error) = super::source_suffix(&backend, &target, &source.oid) else {
            return Err("source suffix accepted oversized metadata".into());
        };
        if !source_error.contains("16777216") {
            return Err("source suffix lost the shared record limit".into());
        }
        let Err(run_error) = super::run_records(&backend, &source.oid, &target, 1) else {
            return Err("run records accepted oversized metadata".into());
        };
        if !run_error.contains("16777216") {
            return Err("run records lost the shared record limit".into());
        }
        Ok(())
    }

    type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

    /// Apply the reference plan, then pad `refs/gitmonger/run/` with stale
    /// slots so it holds `run_refs` refs in total.
    fn applied_with_run_refs(
        run_refs: usize,
    ) -> Result<(gitmonger_fixtures::BlobFixture, crate::ApplyReport)> {
        let fixture = blob_fixture()?;
        let repository = fixture.fixture().repository();
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
        plan.policy.sign = Some(false);
        let applied = apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )?;
        let stale = run_refs
            .checked_sub(1)
            .ok_or("the applied run already holds one run ref")?;
        let head = repository.head_oid()?;
        crate::resource::create_numbered_refs(
            repository,
            &format!("{}stale/", super::RUN_PREFIX),
            stale,
            &head,
        )?;
        Ok((fixture, applied))
    }

    #[test]
    fn backups_and_undo_accept_exactly_the_ref_limit() -> Result {
        let limit = crate::limits::MAX_PROVENANCE_COMMITS;
        let (fixture, applied) = applied_with_run_refs(limit)?;
        let repository = fixture.fixture().repository();

        let listed = super::backups(repository.path(), false, 3, false)?;
        // One backup ref plus `limit` run refs.
        if listed.summary.refs != limit + 1 || listed.summary.paired != 1 {
            return Err(format!("unexpected inventory: {:?}", listed.summary).into());
        }
        // `--keep 0` selects the completed pair and every stale run-only slot.
        let pruned = super::backups(repository.path(), true, 0, false)?;
        if pruned.selected.len() != limit + 1 || pruned.applied {
            return Err("prune preview at the ref limit selected the wrong refs".into());
        }
        let preview = super::undo(repository.path(), false)?;
        if preview.from != applied.head || preview.applied {
            return Err("undo preview at the ref limit selected the wrong slot".into());
        }
        Ok(())
    }

    #[test]
    fn backups_and_undo_refuse_more_refs_than_the_limit() -> Result {
        let limit = crate::limits::MAX_PROVENANCE_COMMITS;
        let (fixture, applied) = applied_with_run_refs(limit + 1)?;
        let repository = fixture.fixture().repository();
        let check = |error: &super::AdminError, operation: &str| -> Result {
            if error.code() != "repo.resources"
                || error.exit_code() != 5
                || !error.message().contains(super::RUN_PREFIX)
                || !error.message().contains(&format!("more than {limit} "))
            {
                return Err(format!(
                    "{operation} returned {} (exit {}): {}",
                    error.code(),
                    error.exit_code(),
                    error.message()
                )
                .into());
            }
            Ok(())
        };

        let Err(error) = super::backups(repository.path(), false, 3, false) else {
            return Err("backups listed more refs than the limit".into());
        };
        check(&error, "backups")?;
        let Err(error) = super::backups(repository.path(), true, 0, true) else {
            return Err("prune accepted more refs than the limit".into());
        };
        check(&error, "backups --prune --apply")?;
        let Err(error) = super::undo(repository.path(), false) else {
            return Err("undo preview accepted more refs than the limit".into());
        };
        check(&error, "undo")?;
        let Err(error) = super::undo(repository.path(), true) else {
            return Err("undo accepted more refs than the limit".into());
        };
        check(&error, "undo --apply")?;
        if repository.head_oid()? != applied.head {
            return Err("refused undo moved the branch".into());
        }
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        if writer.refs(super::RUN_PREFIX)?.len() != limit + 1
            || writer.refs(super::BACKUP_PREFIX)?.len() != 1
        {
            return Err("refused prune removed administrative refs".into());
        }
        Ok(())
    }
}
