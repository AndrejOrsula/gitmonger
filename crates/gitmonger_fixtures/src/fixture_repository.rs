//! Repository plus its base and target commits.

use std::path::Path;

use super::{GitRepository, Result};

/// A repository plus the parent and target commits used by a fixture.
#[derive(Debug)]
pub struct FixtureRepository {
    repository: GitRepository,
    base: String,
    target: String,
}

impl FixtureRepository {
    pub(super) fn new(repository: GitRepository, base: String, target: String) -> Self {
        Self {
            repository,
            base,
            target,
        }
    }

    /// Access the temporary Git repository.
    #[must_use]
    pub fn repository(&self) -> &GitRepository {
        &self.repository
    }

    /// Return the temporary Git repository's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.repository.path()
    }

    /// Return the parent commit id.
    #[must_use]
    pub fn base_oid(&self) -> &str {
        &self.base
    }

    /// Return the target commit id.
    #[must_use]
    pub fn target_oid(&self) -> &str {
        &self.target
    }

    /// Return the target tree id.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error`] if the target revision cannot be resolved by Git.
    pub fn target_tree_oid(&self) -> Result<String> {
        self.repository.tree_oid(&self.target)
    }
}
