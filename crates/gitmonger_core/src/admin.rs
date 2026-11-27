//! Guarded administrative operations for replay history.
//!
//! `apply` is the only operation that creates commits.  This module only
//! inspects the backup/run protocol and, for `undo`, moves one existing branch
//! ref after restoring its existing tree in the working copy; `unlock` removes
//! an operation lock whose owner provably exited.

pub(crate) const BACKUP_PREFIX: &str = "refs/gitmonger/backup/";
pub(crate) const RUN_PREFIX: &str = "refs/gitmonger/run/";
pub(crate) const REPARENT_PREFIX: &str = "refs/gitmonger/reparents/";

mod inventory;
mod listing;
mod prune;
mod reparent;
mod types;
mod undo;
mod unlock;

pub use listing::backups;
pub use types::{
    AdminError, AdminSummary, BackupKind, BackupRef, BackupsReport, LockOwnerReport, UndoReport,
    UnlockReport,
};
pub use undo::undo;
pub use unlock::unlock;

#[cfg(test)]
use crate::limits::MAX_PROVENANCE_PLAN_BYTES;
#[cfg(test)]
use inventory::orphan_count;
#[cfg(test)]
use inventory::parse_slot_ref;
use inventory::{
    Completed, SlotKey, SlotRef, append_orphan_findings, finding, group_slots, groups_for_branch,
    inventory, is_pair, pair, short_branch, summary_for_inventory, valid_targets, with_findings,
};
#[cfg(test)]
use reparent::{read_plan_from_tree, run_records, source_suffix, verify_hunk_edit};

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::error::Error as StdError;

    use gitmonger_fixtures::blob_fixture;
    use gitmonger_vcs::{
        BackendError, CommitRecord, CommitSpec, HunkEdit, Published, RefEdit, RefValue, RepoState,
        SignMode, Signature, Snapshot, Storage, TreeEntry, VcsBackend, Writer,
    };

    use super::prune::{select_prune, selected_ref_index};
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
    fn prune_retention_spares_selected_pairs_behind_failed_runs() {
        let slot = |slot, kind| SlotRef {
            name: format!("refs/gitmonger/{kind:?}/main/{slot}"),
            oid: "abc".to_owned(),
            branch: "main".to_owned(),
            slot,
            kind,
        };
        let select = |entries: &[SlotRef], keep, undoable: &BTreeSet<(&str, u64)>| {
            let valid = entries.iter().map(|entry| entry.name.clone()).collect();
            let groups = group_slots(entries);
            select_prune(&groups, keep, &valid, undoable)
        };

        // A structural pair behind three run-only slots remains protected
        // even when this selector fixture confirms no undoable pairs.
        let structural_pair_behind_runs = [
            slot(1, BackupKind::Backup),
            slot(1, BackupKind::Run),
            slot(2, BackupKind::Run),
            slot(3, BackupKind::Run),
            slot(4, BackupKind::Run),
        ];
        let no_verified_pairs = BTreeSet::new();
        assert_eq!(
            select(&structural_pair_behind_runs, 3, &no_verified_pairs),
            Vec::<String>::new()
        );
        assert_eq!(
            select(&structural_pair_behind_runs, 1, &no_verified_pairs),
            ["refs/gitmonger/Run/main/2", "refs/gitmonger/Run/main/3",]
        );

        // The newest slot and supplied undoable pair stay; older slots go.
        let mixed = [
            slot(1, BackupKind::Backup),
            slot(1, BackupKind::Run),
            slot(2, BackupKind::Backup),
            slot(2, BackupKind::Run),
            slot(3, BackupKind::Run),
            slot(4, BackupKind::Run),
        ];
        assert_eq!(
            select(&mixed, 1, &BTreeSet::from([("main", 2)])),
            [
                "refs/gitmonger/Backup/main/1",
                "refs/gitmonger/Run/main/1",
                "refs/gitmonger/Run/main/3",
            ]
        );
        assert_eq!(select(&mixed, 0, &BTreeSet::new()).len(), mixed.len());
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

        let listed = super::backups(
            repository.path(),
            /* prune */ false,
            3,
            /* write */ false,
        )?;
        if listed.refs.len() != 2 || !listed.selected.is_empty() || !listed.removed.is_empty() {
            return Err("list operation changed or omitted refs".into());
        }

        let planned = super::backups(
            repository.path(),
            /* prune */ true,
            0,
            /* write */ false,
        )?;
        if planned.selected.len() != 2 || !planned.removed.is_empty() || planned.applied {
            return Err("prune preview did not report planned removals".into());
        }
        if super::backups(
            repository.path(),
            /* prune */ false,
            3,
            /* write */ false,
        )?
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

        let report = super::backups(
            repository.path(),
            /* prune */ true,
            0,
            /* write */ true,
        )?;
        if !report.applied || report.selected.len() != 2 || report.removed.len() != 2 {
            return Err("prune apply did not remove the selected refs".into());
        }
        if !super::backups(
            repository.path(),
            /* prune */ false,
            3,
            /* write */ false,
        )?
        .refs
        .is_empty()
        {
            return Err("prune apply left administrative refs".into());
        }
        Ok(())
    }

    #[test]
    fn prune_keeps_valid_backup_orphans_and_older_undoable_pair() {
        let result = (|| -> Result {
            let fixture = blob_fixture()?;
            let repository = fixture.fixture().repository();
            let original = fixture.fixture().base_oid().to_owned();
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
            let backup_ref = applied.backup_ref.as_deref().ok_or("backup ref")?;
            let run_ref = applied.run_ref.as_deref().ok_or("run ref")?;
            let (backup_prefix, slot_text) = backup_ref.rsplit_once('/').ok_or("backup slot")?;
            let (run_prefix, run_slot_text) = run_ref.rsplit_once('/').ok_or("run slot")?;
            let branch = backup_prefix
                .strip_prefix(super::BACKUP_PREFIX)
                .ok_or("backup branch")?;
            assert_eq!(run_prefix.strip_prefix(super::RUN_PREFIX), Some(branch));
            let slot = slot_text.parse::<u64>()?;
            assert_eq!(run_slot_text.parse::<u64>()?, slot);
            let old_run_slot = slot.checked_sub(3).ok_or("old run slot")?;
            let orphan_backup_slot = slot.checked_sub(2).ok_or("orphan backup slot")?;
            let mismatched_slot = slot.checked_add(1).ok_or("mismatched slot")?;
            let newest_run_slot = slot.checked_add(2).ok_or("newest run slot")?;
            let old_run = format!("{run_prefix}/{old_run_slot}");
            let orphan_backup = format!("{backup_prefix}/{orphan_backup_slot}");
            let mismatched_backup = format!("{backup_prefix}/{mismatched_slot}");
            let mismatched_run = format!("{run_prefix}/{mismatched_slot}");
            let newest_run = format!("{run_prefix}/{newest_run_slot}");
            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let runner = writer.runner()?;
            writer.edit_refs(
                &[
                    RefEdit {
                        name: old_run.clone(),
                        expected: None,
                        new: Some(applied.head.clone()),
                    },
                    RefEdit {
                        name: orphan_backup.clone(),
                        expected: None,
                        new: Some(original.clone()),
                    },
                    RefEdit {
                        name: mismatched_backup.clone(),
                        expected: None,
                        new: Some(original),
                    },
                    RefEdit {
                        name: mismatched_run.clone(),
                        expected: None,
                        new: Some(applied.head.clone()),
                    },
                    RefEdit {
                        name: newest_run.clone(),
                        expected: None,
                        new: Some(applied.head),
                    },
                ],
                &runner,
            )?;
            drop(writer);
            assert_ne!(
                repository.tree_oid(&mismatched_backup)?,
                repository.tree_oid(&mismatched_run)?,
                "newer imported pair must have mismatched trees"
            );

            let preview = super::backups(repository.path(), true, 1, false)?;
            assert_eq!(preview.selected.as_slice(), std::slice::from_ref(&old_run));
            assert_eq!(preview.summary.selected, preview.selected.len());
            assert_eq!(preview.removed, Vec::<String>::new());
            assert_eq!(preview.summary.removed, 0);
            assert!(!preview.applied);

            let pruned = super::backups(repository.path(), true, 1, true)?;
            assert!(pruned.applied);
            assert_eq!(pruned.selected.as_slice(), std::slice::from_ref(&old_run));
            assert_eq!(pruned.summary.selected, pruned.selected.len());
            assert_eq!(pruned.removed.as_slice(), std::slice::from_ref(&old_run));
            assert_eq!(pruned.summary.removed, 1);
            let remaining = super::backups(repository.path(), false, 1, false)?;
            let names = remaining
                .refs
                .iter()
                .map(|reference| reference.name.as_str())
                .collect::<BTreeSet<_>>();
            assert!(names.contains(orphan_backup.as_str()));
            assert!(names.contains(backup_ref));
            assert!(names.contains(run_ref));
            assert!(names.contains(mismatched_backup.as_str()));
            assert!(names.contains(mismatched_run.as_str()));
            assert!(names.contains(newest_run.as_str()));
            assert!(!names.contains(old_run.as_str()));
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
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
            edits: 1,
            reject_unbounded: false,
            reject_bounded: false,
            bounded_limit: Cell::new(0),
            record_overrides: BTreeMap::new(),
        };
        let Err(error) = super::listing::backups_backend(&mut backend, true, 0, true) else {
            return Err("injected immediate prune failure unexpectedly succeeded".into());
        };
        let partial = error
            .partial
            .as_ref()
            .ok_or("immediate prune report was not retained")?;
        if partial.selected.len() != 2
            || partial.summary.selected != 2
            || !partial.removed.is_empty()
            || partial.summary.removed != 0
            || !partial.applied
        {
            return Err("empty partial prune report lost cleanup state".into());
        }
        if !error
            .message()
            .contains("no administrative refs were removed before the failure")
        {
            return Err("immediate prune error omitted the zero-removal detail".into());
        }
        let remaining = backend.writer.refs(super::BACKUP_PREFIX)?.len()
            + backend.writer.refs(super::RUN_PREFIX)?.len();
        if remaining != 2 {
            return Err("immediate prune failure removed administrative refs".into());
        }

        let writer = Writer::open(repository.path(), Storage::Persistent)?;
        let mut backend = PruneBackend {
            writer,
            edits: 0,
            reject_unbounded: false,
            reject_bounded: false,
            bounded_limit: Cell::new(0),
            record_overrides: BTreeMap::new(),
        };
        let Err(error) = super::listing::backups_backend(&mut backend, true, 0, true) else {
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
        let backup = parse_slot_ref(
            &backup_name,
            backup_oid,
            super::BACKUP_PREFIX,
            BackupKind::Backup,
        )
        .map_err(std::io::Error::other)?;
        let run = parse_slot_ref(&run_name, run_oid, super::RUN_PREFIX, BackupKind::Run)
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
        let Err(error) = super::reparent::completed(&backend, &backup, &run, None) else {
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
        let limit = MAX_PROVENANCE_COMMITS;
        let (fixture, applied) = applied_with_run_refs(limit)?;
        let repository = fixture.fixture().repository();

        let listed = super::backups(
            repository.path(),
            /* prune */ false,
            3,
            /* write */ false,
        )?;
        // One backup ref plus `limit` run refs.
        if listed.summary.refs != limit + 1 || listed.summary.paired != 1 {
            return Err(format!("unexpected inventory: {:?}", listed.summary).into());
        }
        // `--keep 0` selects the completed pair and every stale run-only slot.
        let pruned = super::backups(
            repository.path(),
            /* prune */ true,
            0,
            /* write */ false,
        )?;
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
        let limit = MAX_PROVENANCE_COMMITS;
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

        let Err(error) = super::backups(
            repository.path(),
            /* prune */ false,
            3,
            /* write */ false,
        ) else {
            return Err("backups listed more refs than the limit".into());
        };
        check(&error, "backups")?;
        let Err(error) = super::backups(
            repository.path(),
            /* prune */ true,
            0,
            /* write */ true,
        ) else {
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
