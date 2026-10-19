//! Guarded administrative operations for replay history.
//!
//! `apply` is the only operation that creates commits.  This module only
//! inspects the backup/run protocol and, for `undo`, moves one existing branch
//! ref after restoring its existing tree in the working copy; `unlock` removes
//! an operation lock whose owner provably exited.

use std::path::Path;

use gitmonger_vcs::write::{BackendError, Storage, Writer};
use gitmonger_vcs::{OwnerState, inspect_lock, remove_stale_lock};
use serde::Serialize;
use thiserror::Error;

use crate::Finding;
#[cfg(test)]
use crate::limits::MAX_PROVENANCE_PLAN_BYTES;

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

mod inventory;
mod listing;
mod prune;
mod reparent;
mod undo;

#[cfg(test)]
use inventory::parse_slot_ref;
use inventory::{
    Completed, SlotKey, SlotRef, append_orphan_findings, finding, group_slots, groups_for_branch,
    inventory, is_pair, orphan_count, pair, short_branch, summary_for_inventory, valid_targets,
    with_findings,
};
use listing::backups_backend;
use reparent::completed;
#[cfg(test)]
use reparent::{read_plan_from_tree, run_records, source_suffix, verify_hunk_edit};
use undo::undo_backend;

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

    use super::prune::selected_ref_index;
    use super::{
        BackupKind, SlotRef, append_orphan_findings, group_slots, orphan_count, parse_slot_ref,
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
