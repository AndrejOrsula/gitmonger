//! Run-slot reservation, the current-branch check and failed-run cleanup.

use super::ApplyError;

use std::fmt::Write as _;
use std::path::PathBuf;

use gitmonger_vcs::write::{BackendError, RefEdit, Signature, VcsBackend};

pub(super) fn cleanup_failed_run<B: VcsBackend>(
    backend: &mut B,
    branch: &str,
    source: &str,
    runner: &Signature,
    backup: String,
    run: String,
    error: &mut ApplyError,
) {
    let _cleanup = tracing::info_span!("cleanup").entered();
    let run_head = match backend.ref_value(&run) {
        Ok(Some(head)) => {
            error.run_ref = Some(run);
            Some(Some(head))
        }
        Ok(None) => Some(None),
        Err(failure) => {
            let _ = write!(error.message, "; cannot inspect run ref: {failure}");
            None
        }
    };
    // The backup is the only `undo` target. A failed publication rollback can
    // leave the branch on this run's replay; keep the backup then, or whenever
    // that cannot be ruled out. A branch moved by another writer still has the
    // source as an ancestor, so its backup is released as before.
    let retained = match backend.ref_value(branch) {
        Ok(Some(current)) if current != source => match &run_head {
            Some(Some(head)) => (head == &current).then_some("still names this run's replay"),
            Some(None) => None,
            None => Some("may name this run's replay"),
        },
        Ok(_) => None,
        Err(_) => Some("cannot be inspected"),
    };
    if let Some(reason) = retained {
        let _ = write!(
            error.message,
            "; backup {backup} retained: {branch} {reason}"
        );
        return;
    }
    if let Err(failure) = backend.edit_refs(
        &[RefEdit {
            name: backup,
            expected: Some(source.to_owned()),
            new: None,
        }],
        runner,
    ) {
        let _ = write!(error.message, "; backup cleanup failed: {failure}");
    }
}

pub(super) fn assert_current<B: VcsBackend>(
    backend: &B,
    branch: &str,
    source: &str,
    allowed_untracked: &[PathBuf],
) -> Result<(), ApplyError> {
    let state = backend.state().map_err(ApplyError::backend)?;
    if state.branch.as_deref() != Some(branch) || state.head.as_deref() != Some(source) {
        return Err(ApplyError::new(
            "repo.branch_moved",
            5,
            "branch or HEAD changed during replay",
        ));
    }
    if state.dirty {
        if !allowed_untracked.is_empty() {
            let dirty = backend
                .dirtied_against(source)
                .map_err(ApplyError::backend)?;
            if dirty.tracked.is_empty()
                && dirty
                    .untracked
                    .iter()
                    .all(|path| allowed_untracked.contains(path))
            {
                return Ok(());
            }
        }
        return Err(ApplyError::new(
            "repo.dirty",
            5,
            "working copy changed during replay",
        ));
    }
    Ok(())
}

#[derive(Debug)]
pub(super) struct ReservedSlotRefs {
    pub(super) backup: String,
    pub(super) run: String,
}

pub(super) fn reserve_slot<B: VcsBackend>(
    backend: &mut B,
    branch: &str,
    source: &str,
    runner: &Signature,
    now: i64,
) -> Result<ReservedSlotRefs, ApplyError> {
    let branch = branch.strip_prefix("refs/heads/").ok_or_else(|| {
        ApplyError::new(
            "repo.detached",
            5,
            format!("HEAD refers to `{branch}`, which is not a local branch"),
        )
    })?;
    let backup_prefix = format!("refs/gitmonger/backup/{branch}/");
    let run_prefix = format!("refs/gitmonger/run/{branch}/");
    let receipt_prefix = format!("refs/gitmonger/reparents/{branch}/");
    // Every branch shares the inventories `backups`, prune and `undo` read, so
    // the room check covers each whole prefix, not only this branch's slots.
    for prefix in [
        crate::admin::BACKUP_PREFIX,
        crate::admin::RUN_PREFIX,
        crate::admin::REPARENT_PREFIX,
    ] {
        crate::resource::ensure_gitmonger_ref_room(backend, prefix).map_err(ApplyError::backend)?;
    }
    let mut slot = u64::try_from(now)
        .map_err(|_| ApplyError::new("repo.clock", 5, "clock predates the Unix epoch"))?;
    for prefix in [&backup_prefix, &run_prefix, &receipt_prefix] {
        let references =
            crate::resource::gitmonger_refs(backend, prefix).map_err(ApplyError::backend)?;
        for reference in references {
            if let Some(existing) = reference
                .name
                .strip_prefix(prefix)
                .and_then(|tail| tail.parse::<u64>().ok())
            {
                slot = slot.max(existing.checked_add(1).ok_or_else(|| {
                    ApplyError::new("repo.refs", 5, "run slot namespace exhausted")
                })?);
            }
        }
    }
    for _ in 0..32 {
        let backup = format!("{backup_prefix}{slot}");
        let run = format!("{run_prefix}{slot}");
        let receipt = format!("{receipt_prefix}{slot}");
        if backend
            .ref_value(&run)
            .map_err(ApplyError::backend)?
            .is_none()
            && backend
                .ref_value(&receipt)
                .map_err(ApplyError::backend)?
                .is_none()
        {
            match backend.edit_refs(
                &[RefEdit {
                    name: backup.clone(),
                    expected: None,
                    new: Some(source.into()),
                }],
                runner,
            ) {
                Ok(()) => return Ok(ReservedSlotRefs { backup, run }),
                Err(error) => handle_reservation_failure(backend, &backup, source, runner, error)?,
            }
        }
        slot = slot
            .checked_add(1)
            .ok_or_else(|| ApplyError::new("repo.refs", 5, "run slot namespace exhausted"))?;
    }
    Err(ApplyError::new(
        "repo.refs",
        5,
        "concurrent runs prevented reserving a slot",
    ))
}

fn handle_reservation_failure<B: VcsBackend>(
    backend: &mut B,
    backup: &str,
    source: &str,
    runner: &Signature,
    failure: BackendError,
) -> Result<(), ApplyError> {
    let was_commit_failure = failure.code() == "repo.ref_commit";
    let mut error = ApplyError::backend(failure);
    let current = match backend.ref_value(backup) {
        Ok(current) => current,
        Err(inspect) => {
            let _ = write!(
                error.message,
                "; cannot inspect reserved backup {backup}: {inspect}"
            );
            return Err(error);
        }
    };
    if error.code() == "repo.ref_prepare" && current.is_some() {
        return Ok(());
    }
    if was_commit_failure && current.as_deref() == Some(source) {
        if let Err(cleanup) = backend.edit_refs(
            &[RefEdit {
                name: backup.into(),
                expected: Some(source.into()),
                new: None,
            }],
            runner,
        ) {
            let _ = write!(
                error.message,
                "; cannot remove reserved backup {backup}: {cleanup}"
            );
        }
    } else if was_commit_failure && current.is_some() {
        let _ = write!(
            error.message,
            "; reserved backup {backup} changed concurrently; left untouched"
        );
    }
    Err(error)
}
