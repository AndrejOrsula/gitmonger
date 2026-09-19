//! Exclusive working-copy lock for gate sessions.

use std::path::Path;

use crate::write::{BackendError, Storage, Writer};

const GATE_LOCK_RESOURCE: &str = "gitmonger-gate";

/// RAII guard for the repository's exclusive gate lock.
///
/// The lock file is `<git-dir>/gitmonger-gate.lock`, independent of Git's
/// index lock. Dropping this guard releases only the lock acquired by this
/// guard. A process that exits without running destructors can leave the lock
/// behind for explicit operator cleanup.
#[must_use = "dropping a GateLock immediately releases the gate lock"]
#[derive(Debug)]
pub struct GateLock {
    marker: gix::lock::Marker,
}

impl GateLock {
    /// Acquire the gate lock in `git_dir` without waiting.
    ///
    /// # Errors
    ///
    /// Returns the gix lock error when another gate session owns the lock or
    /// the lock file cannot be created.
    pub(crate) fn acquire(git_dir: &Path) -> Result<Self, BackendError> {
        let resource = git_dir.join(GATE_LOCK_RESOURCE);
        gix::lock::Marker::acquire_to_hold_resource(
            &resource,
            gix::lock::acquire::Fail::Immediately,
            None,
        )
        .map(|marker| Self { marker })
        .map_err(|source| BackendError::Repository {
            code: "repo.gate_lock".to_owned(),
            message: format!(
                "could not acquire gate lock `{}`: {source}",
                resource.with_extension("lock").display()
            ),
        })
    }

    /// Return the path of the lock file held by this guard.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.marker.lock_path()
    }
}

impl Writer {
    /// Acquire the exclusive working-copy lock for a gate session.
    ///
    /// Memory-backed writers cannot acquire a working-copy lock because they
    /// do not persist repository state.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Unsupported`] for memory storage, or a
    /// repository error when the lock is already held or cannot be created.
    pub fn acquire_gate_lock(&self) -> Result<GateLock, BackendError> {
        if self.storage == Storage::Memory {
            return Err(BackendError::Unsupported {
                operation: "gate lock".to_owned(),
                message: "gate locks are unavailable in memory storage".to_owned(),
            });
        }
        GateLock::acquire(self.repo.git_dir())
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;

    use gitmonger_fixtures::GitRepository;

    use super::Writer;
    use crate::{BackendError, Storage};

    type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

    #[test]
    fn persistent_gate_lock_is_exclusive_and_released() {
        let result = (|| -> Result {
            let repository = GitRepository::new()?;
            let writer = Writer::open(repository.path(), Storage::Persistent)?;
            let second_writer = Writer::open(repository.path(), Storage::Persistent)?;
            let lock_path = repository.path().join(".git/gitmonger-gate.lock");

            let first = writer.acquire_gate_lock()?;
            assert_eq!(first.path(), lock_path);
            assert!(lock_path.is_file());
            assert!(!repository.path().join(".git/index.lock").exists());
            let second = second_writer
                .acquire_gate_lock()
                .expect_err("a second gate session must fail while the first owns the lock");
            assert!(matches!(
                second,
                BackendError::Repository { ref code, .. } if code == "repo.gate_lock"
            ));

            drop(first);
            assert!(!lock_path.exists());
            let retry = writer.acquire_gate_lock()?;
            assert!(lock_path.is_file());
            drop(retry);
            assert!(!lock_path.exists());
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn memory_writer_cannot_acquire_gate_lock() {
        let result = (|| -> Result {
            let repository = GitRepository::new()?;
            let writer = Writer::open(repository.path(), Storage::Memory)?;
            let error = writer
                .acquire_gate_lock()
                .expect_err("memory storage must not acquire a working-copy lock");
            assert_eq!(error.code(), "repo.unsupported");
            assert!(!repository.path().join(".git/gitmonger-gate.lock").exists());
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }
}
