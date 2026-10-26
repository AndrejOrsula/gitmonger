//! The object and reference operations consumed by replay.

use std::path::PathBuf;

use crate::inspect::{Snapshot, TreeEntry};
use crate::{CheckoutState, Dirty, OperationLock};

use super::support;
use super::{
    BackendError, CommitRecord, CommitSpec, HunkEdit, Published, RefEdit, RefValue, RepoState,
    Signature,
};

/// The object and reference operations consumed by replay.
pub trait VcsBackend {
    /// Inspect a target and base revision.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when repository inspection fails.
    fn inspect(&self, target: &str, base: &str) -> Result<Snapshot, BackendError>;
    /// Read current `HEAD`, branch, and dirty state.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when repository state cannot be read.
    fn state(&self) -> Result<RepoState, BackendError>;
    /// Read the complete commit record for a revision.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the revision or commit cannot be read.
    fn read_commit(&self, revision: &str) -> Result<CommitRecord, BackendError>;
    /// Return the root tree id for a revision.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the revision or tree cannot be read.
    fn tree_of(&self, revision: &str) -> Result<String, BackendError>;
    /// Build a tree from `base_tree`, copying only designated leaves from `target_tree`.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when a tree or path cannot be read or edited.
    fn build_tree(
        &mut self,
        base_tree: &str,
        target_tree: &str,
        paths: &[String],
    ) -> Result<String, BackendError>;
    /// Build a tree from whole-path copies and explicit cumulative hunk blobs.
    ///
    /// Backends which do not implement hunk edits retain the existing
    /// whole-path behavior:
    /// calls without hunk edits delegate to [`Self::build_tree`], while calls
    /// with hunk edits return a typed unsupported error.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when a tree or path cannot be read or edited,
    /// or when the backend does not support hunk edits.
    fn build_tree_with_hunks(
        &mut self,
        base_tree: &str,
        target_tree: &str,
        paths: &[String],
        hunks: &[HunkEdit],
    ) -> Result<String, BackendError> {
        if hunks.is_empty() {
            self.build_tree(base_tree, target_tree, paths)
        } else {
            Err(BackendError::Unsupported {
                operation: "build_tree_with_hunks".to_owned(),
                message: "hunk tree construction is unsupported by this backend".to_owned(),
            })
        }
    }
    /// Write a commit object and return its object id.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the commit cannot be written or signed.
    fn commit(&mut self, spec: &CommitSpec) -> Result<String, BackendError>;
    /// Write an unsigned plan-provenance commit below `parent`.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the plan commit cannot be written.
    fn store_plan(
        &mut self,
        parent: &str,
        text: &str,
        committer: &Signature,
    ) -> Result<String, BackendError>;
    /// Return the configured repository committer identity.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when no valid identity is configured.
    fn runner(&self) -> Result<Signature, BackendError>;
    /// Return whether the repository's default config requests signing.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when signing configuration cannot be read.
    fn signing_default(&self) -> Result<bool, BackendError>;
    /// Return Git's signature status character for a commit.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when Git cannot inspect the commit.
    fn signature_state(&self, oid: &str) -> Result<char, BackendError>;
    /// Return the peeled object id at a reference, if the reference exists.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the reference cannot be read.
    fn ref_value(&self, name: &str) -> Result<Option<String>, BackendError>;
    /// Return direct object references under a prefix.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when reference iteration fails.
    fn refs(&self, prefix: &str) -> Result<Vec<RefValue>, BackendError>;
    /// Return direct object references under a prefix, refusing more than
    /// `limit` references.
    ///
    /// The default checks the values returned by [`Self::refs`] after a
    /// custom backend materializes them. Production [`super::Writer`] overrides this
    /// method to stop iterating at the first reference beyond `limit`,
    /// counting symbolic references it does not return, so it never retains
    /// more than `limit` values.
    ///
    /// # Errors
    ///
    /// Returns `repo.resources` when more than `limit` references exist under
    /// `prefix`, or the underlying reference-iteration error.
    fn refs_bounded(&self, prefix: &str, limit: usize) -> Result<Vec<RefValue>, BackendError> {
        let values = self.refs(prefix)?;
        if values.len() > limit {
            return Err(support::ref_limit_error(prefix, limit));
        }
        Ok(values)
    }
    /// Apply ordered compare-and-swap reference edits.
    /// `repo.ref_prepare` means preparation failed before any ref writes.
    /// `repo.ref_commit` means preparation succeeded and writes may be partial.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when validation, preparation, or commit fails.
    fn edit_refs(&mut self, edits: &[RefEdit], committer: &Signature) -> Result<(), BackendError>;
    /// Return publication reachability and the configured upstream.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when references or history cannot be read.
    fn published(&self, target: &str, branch: &str) -> Result<Published, BackendError>;
    /// Read a blob's exact bytes.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the object is not a readable blob.
    fn read_blob(&self, oid: &str) -> Result<Vec<u8>, BackendError>;
    /// Read a blob subject to a caller-provided decoded byte limit.
    ///
    /// The default checks bytes returned by a custom backend. Production
    /// [`super::Writer`] overrides this method to check the object header before
    /// materializing blob contents.
    ///
    /// # Errors
    /// Returns `repo.resources` when the blob exceeds `limit`, or the underlying
    /// object-read error.
    fn read_blob_bounded(&self, oid: &str, limit: usize) -> Result<Vec<u8>, BackendError> {
        let bytes = self.read_blob(oid)?;
        if bytes.len() > limit {
            return Err(BackendError::new(
                "repo.resources",
                format!(
                    "blob `{oid}` has {} bytes; limit is {limit} bytes",
                    bytes.len()
                ),
            ));
        }
        Ok(bytes)
    }
    /// Read immediate entries from a tree.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the object is not a readable tree.
    fn read_tree(&self, tree: &str) -> Result<Vec<(String, TreeEntry)>, BackendError>;
    /// Read immediate tree entries subject to an object-size limit.
    ///
    /// The default checks the materialized entries returned by a custom
    /// backend using Git's serialized entry size: octal mode, space, name,
    /// NUL, and binary object id. SHA-1, SHA-256, and other even-length hex
    /// object ids are supported. Production [`super::Writer`] overrides this method
    /// to inspect the tree object header before decoding it.
    ///
    /// # Errors
    ///
    /// Returns `repo.resources` when the tree exceeds `limit`, or the
    /// underlying object-read error.
    fn read_tree_bounded(
        &self,
        tree: &str,
        limit: usize,
    ) -> Result<Vec<(String, TreeEntry)>, BackendError> {
        let entries = self.read_tree(tree)?;
        let mut bytes = 0usize;
        for (name, entry) in &entries {
            let entry_bytes = support::serialized_tree_entry_bytes(tree, name, entry)?;
            bytes = bytes.checked_add(entry_bytes).ok_or_else(|| {
                BackendError::new(
                    "repo.resources",
                    format!("tree `{tree}` entry accounting overflowed"),
                )
            })?;
            if bytes > limit {
                return Err(BackendError::new(
                    "repo.resources",
                    format!(
                        "tree `{tree}` materialized entries use {bytes} bytes; limit is {limit} bytes"
                    ),
                ));
            }
        }
        Ok(entries)
    }
    /// Return the repository work-tree path.
    ///
    /// Backends without an in-place work-tree operation return a typed
    /// unsupported error by default.
    ///
    /// # Errors
    ///
    /// Always returns [`BackendError::Unsupported`] by default.
    fn work_dir(&self) -> Result<PathBuf, BackendError> {
        Err(BackendError::Unsupported {
            operation: "work_dir".to_owned(),
            message: "working-copy access is unsupported by this backend".to_owned(),
        })
    }
    /// Capture the current `HEAD` object and symbolic branch.
    ///
    /// Backends without an in-place work-tree operation return a typed
    /// unsupported error by default.
    ///
    /// # Errors
    ///
    /// Always returns [`BackendError::Unsupported`] by default.
    fn checkout_state(&self) -> Result<CheckoutState, BackendError> {
        Err(BackendError::Unsupported {
            operation: "checkout_state".to_owned(),
            message: "checkout state is unsupported by this backend".to_owned(),
        })
    }
    /// Check out a commit into the repository work-tree.
    ///
    /// Backends without an in-place work-tree operation return a typed
    /// unsupported error by default.
    ///
    /// # Errors
    ///
    /// Always returns [`BackendError::Unsupported`] by default.
    fn checkout(&mut self, _commit: &str) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "checkout".to_owned(),
            message: "working-copy checkout is unsupported by this backend".to_owned(),
        })
    }
    /// Return tracked and untracked paths relative to a commit.
    ///
    /// Backends without an in-place work-tree operation return a typed
    /// unsupported error by default.
    ///
    /// # Errors
    ///
    /// Always returns [`BackendError::Unsupported`] by default.
    fn dirtied_against(&self, _commit: &str) -> Result<Dirty, BackendError> {
        Err(BackendError::Unsupported {
            operation: "dirtied_against".to_owned(),
            message: "working-copy status is unsupported by this backend".to_owned(),
        })
    }
    /// Restore selected tracked paths to a commit.
    ///
    /// Backends without an in-place work-tree operation return a typed
    /// unsupported error by default.
    ///
    /// # Errors
    ///
    /// Always returns [`BackendError::Unsupported`] by default.
    fn restore_tracked(&mut self, _commit: &str, _paths: &[PathBuf]) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "restore_tracked".to_owned(),
            message: "tracked restoration is unsupported by this backend".to_owned(),
        })
    }
    /// Restore the work-tree and original `HEAD` shape.
    ///
    /// Backends without an in-place work-tree operation return a typed
    /// unsupported error by default.
    ///
    /// # Errors
    ///
    /// Always returns [`BackendError::Unsupported`] by default.
    fn restore_checkout(&mut self, _state: &CheckoutState) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "restore_checkout".to_owned(),
            message: "working-copy restoration is unsupported by this backend".to_owned(),
        })
    }
    /// Read the raw gate-cache note for a tree.
    ///
    /// Backends without notes support return a typed unsupported error by
    /// default.
    ///
    /// # Errors
    ///
    /// Always returns [`BackendError::Unsupported`] by default.
    fn gate_note(&self, _tree: &str) -> Result<Option<Vec<u8>>, BackendError> {
        Err(BackendError::Unsupported {
            operation: "gate_note".to_owned(),
            message: "gate notes are unsupported by this backend".to_owned(),
        })
    }
    /// Replace the raw gate-cache note for a tree.
    ///
    /// Backends without notes support return a typed unsupported error by
    /// default.
    ///
    /// # Errors
    ///
    /// Always returns [`BackendError::Unsupported`] by default.
    fn write_gate_note(
        &mut self,
        _tree: &str,
        _note: &[u8],
        _committer: &Signature,
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "write_gate_note".to_owned(),
            message: "gate notes are unsupported by this backend".to_owned(),
        })
    }
    /// Take the exclusive repository operation lock.
    ///
    /// Backends without persistent repository state return a typed
    /// unsupported error by default.
    ///
    /// # Errors
    ///
    /// Always returns [`BackendError::Unsupported`] by default.
    fn acquire_operation_lock(&self) -> Result<OperationLock, BackendError> {
        Err(BackendError::Unsupported {
            operation: "acquire_operation_lock".to_owned(),
            message: "operation locking is unsupported by this backend".to_owned(),
        })
    }
}
