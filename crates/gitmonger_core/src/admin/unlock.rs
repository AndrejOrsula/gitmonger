//! Inspection and guarded removal of stale operation locks.

use std::path::Path;

use gitmonger_vcs::OwnerState;
use gitmonger_vcs::write::{Storage, Writer};

use super::{AdminError, LockOwnerReport, UnlockReport};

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
    let Some(inspection) = gitmonger_vcs::inspect_lock(common_dir).map_err(AdminError::from)?
    else {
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
        gitmonger_vcs::remove_stale_lock(&inspection).map_err(AdminError::from)?;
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
