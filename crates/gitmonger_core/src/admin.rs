//! Guarded administrative operations for replay history.
//!
//! `apply` is the only operation that creates commits.  This module only
//! inspects the backup/run protocol and, for `undo`, moves one existing branch
//! ref after restoring its existing tree in the working copy.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use gitmonger_vcs::write::{
    BackendError, CommitRecord, HunkEdit, RefEdit, Storage, VcsBackend, Writer,
};
use serde::Serialize;
use thiserror::Error;

use crate::{Finding, PlanFormat, Severity, check_with_catalog, model};

const BACKUP_PREFIX: &str = "refs/gitmonger/backup/";
const RUN_PREFIX: &str = "refs/gitmonger/run/";

/// Error returned by [`undo`] and [`backups`].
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
    /// Number of refs returned by the two administrative prefixes.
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
    undo_backend(&mut backend, write)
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
    let mut orphaned = 0usize;
    for (key, members) in &groups {
        if !is_pair(members) {
            orphaned = orphaned.saturating_add(members.len());
            findings.push(finding(
                "admin.orphan_ref",
                format!("slot {}/{} has no matching backup/run ref", key.0, key.1),
            ));
        }
    }

    let selected = if prune {
        select_prune(&groups, keep, &valid)
    } else {
        Vec::new()
    };
    let paired = groups.values().filter(|members| is_pair(members)).count();
    let mut removed = Vec::new();
    if write {
        let runner = backend.runner().map_err(AdminError::from)?;
        for entry in &inventory.entries {
            if !selected.iter().any(|name| name == &entry.name) {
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
        match completed(backend, backup, run) {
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
        restore_after_ref_error(backend, &report.branch, completed, &mut admin_error);
        return Err(admin_error);
    }
    let after = backend
        .state()
        .map_err(|error| with_findings(AdminError::from(error), &report.findings))?;
    if after.branch.as_deref() != Some(report.branch.as_str())
        || after.head.as_deref() != Some(completed.backup.oid.as_str())
        || after.dirty
    {
        let mut error = AdminError::repository(
            "repo.undo_postcondition",
            "branch or working copy changed after undo publication",
        );
        error.findings.clone_from(&report.findings);
        restore_after_ref_error(backend, &report.branch, completed, &mut error);
        return Err(error);
    }
    report.applied = true;
    Ok(())
}

fn restore_after_ref_error(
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

    // `read-tree` itself refuses tracked or untracked changes, so this call
    // cannot overwrite new user dirt introduced during the failed CAS.
    if let Err(failure) = backend.checkout_tree(&completed.backup.oid, &completed.run.oid) {
        let _ = write!(error.message, "; cannot restore working tree: {failure}");
    }
}

fn completed<B: VcsBackend>(
    backend: &B,
    backup: &SlotRef,
    run: &SlotRef,
) -> Result<Completed, String> {
    let source = backend
        .read_commit(&backup.oid)
        .map_err(|error| error.to_string())?;
    let result = backend
        .read_commit(&run.oid)
        .map_err(|error| error.to_string())?;
    if source.tree != result.tree {
        return Err(format!(
            "backup tree {} differs from run tree {}",
            source.tree, result.tree
        ));
    }
    let plan_name = format!("refs/gitmonger/plans/{}", backup.oid);
    let plan_oid = backend
        .ref_value(&plan_name)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("published provenance `{plan_name}` is missing"))?;
    let plan_commit = backend
        .read_commit(&plan_oid)
        .map_err(|error| error.to_string())?;
    if !reaches(
        &backend_read_commit(backend, &plan_oid)?,
        &backup.oid,
        backend,
    )? {
        return Err(format!(
            "provenance `{plan_name}` is not parented on backup {}",
            backup.oid
        ));
    }
    let tree = backend
        .read_tree(&plan_commit.tree)
        .map_err(|error| error.to_string())?;
    let Some((_, plan_entry)) = tree.iter().find(|(path, _)| path == "plan.toml") else {
        return Err("provenance tree has no plan.toml entry".to_owned());
    };
    if tree.len() != 1 || plan_entry.mode != 0o100_644 {
        return Err("provenance tree has unexpected entries".to_owned());
    }
    let plan_text = backend
        .read_blob(&plan_entry.oid)
        .map_err(|error| error.to_string())?;
    let plan_text = std::str::from_utf8(&plan_text)
        .map_err(|error| format!("plan provenance is not UTF-8: {error}"))?;
    let plan = model::parse(plan_text, PlanFormat::Toml)
        .map_err(|error| format!("plan provenance is invalid: {error}"))?;
    if plan.meta.target != backup.oid {
        return Err(format!(
            "plan target {} does not name backup {}",
            plan.meta.target, backup.oid
        ));
    }
    let base = source
        .parents
        .first()
        .ok_or_else(|| "backup target has no parent".to_owned())?;
    if plan.meta.base != *base {
        return Err(format!(
            "plan base {} does not name target parent {}",
            plan.meta.base, base
        ));
    }
    let snapshot = backend
        .inspect(&plan.meta.target, &plan.meta.base)
        .map_err(|error| error.to_string())?;
    // The source target is intentionally no longer the current branch head:
    // a completed run points HEAD at its final commit.  The branch/dirty
    // guards happen in `undo_backend`; here the snapshot is used only for
    // deterministic plan coverage and policy validation.
    let mut coverage_snapshot = snapshot.clone();
    coverage_snapshot.head = Some(coverage_snapshot.target.clone());
    let catalog =
        crate::hunks::Catalog::read(backend, &snapshot).map_err(|error| error.to_string())?;
    let checked = check_with_catalog(&plan, &coverage_snapshot, &catalog);
    if !checked.ok() {
        return Err("published plan no longer passes coverage checks".to_owned());
    }
    if snapshot.target_tree != source.tree {
        return Err("published plan target tree differs from backup".to_owned());
    }
    verify_run_chain(backend, &result, &plan, &base.clone(), &catalog)?;
    Ok(Completed {
        backup: backup.clone(),
        run: run.clone(),
    })
}

fn verify_run_chain<B: VcsBackend>(
    backend: &B,
    result: &CommitRecord,
    plan: &crate::Plan,
    base: &str,
    catalog: &crate::hunks::Catalog,
) -> Result<(), String> {
    if plan.units.is_empty() {
        return Err("published plan contains no units".to_owned());
    }
    let mut current = result.clone();
    let mut records = Vec::new();
    let mut count = 0usize;
    loop {
        if current.parents.len() != 1 {
            return Err("run contains a merge or root commit".to_owned());
        }
        count = count.saturating_add(1);
        if count > plan.units.len() {
            return Err("run has more commits than published plan units".to_owned());
        }
        records.push(current.clone());
        let parent = current
            .parents
            .first()
            .ok_or_else(|| "run parent disappeared".to_owned())?;
        if parent == base {
            break;
        }
        current = backend
            .read_commit(parent)
            .map_err(|error| error.to_string())?;
    }
    if count != plan.units.len() {
        return Err(format!(
            "run has {count} commits but published plan has {} units",
            plan.units.len()
        ));
    }
    records.reverse();
    let mut parent = base.to_owned();
    let mut selected = BTreeMap::new();
    for (unit, record) in plan.units.iter().zip(records.iter()) {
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
        let expected_paths = unit_paths(unit);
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
            verify_hunk_edit(backend, record, edit, &snapshot.changes)?;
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

fn unit_paths(unit: &crate::Unit) -> BTreeSet<String> {
    unit.paths
        .iter()
        .cloned()
        .chain(unit.hunks.iter().map(|hunk| hunk.path.clone()))
        .collect()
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
                .read_blob(&after.oid)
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

fn backend_read_commit<B: VcsBackend>(backend: &B, oid: &str) -> Result<CommitRecord, String> {
    backend.read_commit(oid).map_err(|error| error.to_string())
}

fn reaches<B: VcsBackend>(start: &CommitRecord, target: &str, backend: &B) -> Result<bool, String> {
    let mut current = start.clone();
    for _ in 0..4096 {
        if current.parents.iter().any(|parent| parent == target) {
            return Ok(true);
        }
        let Some(parent) = current.parents.first() else {
            return Ok(false);
        };
        current = backend
            .read_commit(parent)
            .map_err(|error| error.to_string())?;
    }
    Err("provenance parent chain exceeds safety bound".to_owned())
}

fn inventory<B: VcsBackend>(backend: &B) -> Result<Inventory, AdminError> {
    let mut refs = Vec::new();
    refs.extend(backend.refs(BACKUP_PREFIX).map_err(AdminError::from)?);
    refs.extend(backend.refs(RUN_PREFIX).map_err(AdminError::from)?);
    refs.sort_by(|left, right| left.name.cmp(&right.name));

    let mut entries = Vec::new();
    let mut findings = Vec::new();
    let mut malformed = 0usize;
    for reference in &refs {
        let (prefix, kind) = if reference.name.starts_with(BACKUP_PREFIX) {
            (BACKUP_PREFIX, BackupKind::Backup)
        } else if reference.name.starts_with(RUN_PREFIX) {
            (RUN_PREFIX, BackupKind::Run)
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
    let mut selected = Vec::new();
    for ((branch, slot), members) in groups {
        let slots = by_branch
            .get(branch.as_str())
            .map_or(&[][..], Vec::as_slice);
        let retained = keep != 0 && slots.iter().take(keep).any(|item| item == slot);
        if retained {
            continue;
        }
        let paired = is_pair(members);
        for entry in members {
            // A backup-only orphan is retained for diagnosis.  A run-only
            // object is a failed build result and can be pruned once its
            // object is proven readable; malformed refs never reach here.
            let safe = (paired || entry.kind == BackupKind::Run) && valid.contains(&entry.name);
            if safe {
                selected.push(entry.name.clone());
            }
        }
    }
    selected.sort();
    selected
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

fn summary_for_inventory(
    inventory: &Inventory,
    groups: &BTreeMap<SlotKey, Vec<&SlotRef>>,
) -> AdminSummary {
    let paired = groups.values().filter(|members| is_pair(members)).count();
    let orphaned = groups
        .values()
        .filter(|members| !is_pair(members))
        .map(Vec::len)
        .sum();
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
    use std::error::Error as StdError;

    use gitmonger_fixtures::blob_fixture;
    use gitmonger_vcs::{
        BackendError, CommitRecord, CommitSpec, Published, RefEdit, RefValue, RepoState, Signature,
        Snapshot, Storage, TreeEntry, VcsBackend, Writer,
    };

    use super::{BackupKind, parse_slot_ref};
    use crate::{ApplyOptions, PlanFormat, apply, model};

    type BackendResult<T> = std::result::Result<T, BackendError>;

    struct PruneBackend {
        writer: Writer,
        edits: usize,
    }

    impl VcsBackend for PruneBackend {
        fn inspect(&self, target: &str, base: &str) -> BackendResult<Snapshot> {
            self.writer.inspect(target, base)
        }

        fn state(&self) -> BackendResult<RepoState> {
            self.writer.state()
        }

        fn read_commit(&self, revision: &str) -> BackendResult<CommitRecord> {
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
            self.writer.read_blob(oid)
        }

        fn read_tree(&self, tree: &str) -> BackendResult<Vec<(String, TreeEntry)>> {
            self.writer.read_tree(tree)
        }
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
        let mut backend = PruneBackend { writer, edits: 0 };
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

    type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;
}
