//! Object and reference operations used by replay.

use std::path::PathBuf;

use crate::inspect::{Snapshot, TreeEntry};
use crate::{CheckoutState, Dirty, OperationLock};

use super::support;
use super::{
    BackendError, CommitRecord, CommitSpec, HunkEdit, Published, RefEdit, RefValue, RepoState,
    Signature,
};

/// Object and reference operations used by replay.
pub trait VcsBackend {
    /// Inspect a target and base revision without writing repository state.
    ///
    /// # Errors
    /// Repository inspection failed.
    fn inspect(&self, target: &str, base: &str) -> Result<Snapshot, BackendError>;
    /// Read current `HEAD`, branch, and dirty state.
    ///
    /// # Errors
    /// The repository state is unreadable.
    fn state(&self) -> Result<RepoState, BackendError>;
    /// Read a revision's commit record, including its headers and identities.
    ///
    /// # Errors
    /// The revision or commit is unreadable.
    fn read_commit(&self, revision: &str) -> Result<CommitRecord, BackendError>;
    /// Return the root tree id for a revision.
    ///
    /// # Errors
    /// The revision or tree is unreadable.
    fn tree_of(&self, revision: &str) -> Result<String, BackendError>;
    /// Copy designated leaves from `target_tree` into `base_tree`.
    ///
    /// # Errors
    /// A tree or path could not be read or updated.
    fn build_tree(
        &mut self,
        base_tree: &str,
        target_tree: &str,
        paths: &[String],
    ) -> Result<String, BackendError>;
    /// Apply whole-path copies and explicit cumulative hunk blobs to a tree.
    ///
    /// The default delegates whole-path edits to [`Self::build_tree`].
    ///
    /// # Errors
    /// An input tree or path is unreadable, the edit failed, or hunks are unsupported.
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
    /// Write and return a commit object, using `spec.sign` for signing.
    ///
    /// # Errors
    /// Writing or signing the commit failed.
    fn commit(&mut self, spec: &CommitSpec) -> Result<String, BackendError>;
    /// Write an unsigned commit recording the plan below `parent`.
    ///
    /// # Errors
    /// Writing the plan commit failed.
    fn store_plan(
        &mut self,
        parent: &str,
        text: &str,
        committer: &Signature,
    ) -> Result<String, BackendError>;
    /// Return the configured repository committer identity.
    ///
    /// # Errors
    /// The committer identity is missing or invalid.
    fn runner(&self) -> Result<Signature, BackendError>;
    /// Return whether repository configuration requests commit signing.
    ///
    /// # Errors
    /// The signing configuration is unreadable.
    fn signing_default(&self) -> Result<bool, BackendError>;
    /// Return Git's signature status character for a commit.
    ///
    /// # Errors
    /// Git could not inspect the commit.
    fn signature_state(&self, oid: &str) -> Result<char, BackendError>;
    /// Return the peeled object id at a reference, if it exists.
    ///
    /// # Errors
    /// Reading the reference failed.
    fn ref_value(&self, name: &str) -> Result<Option<String>, BackendError>;
    /// Return direct object references under a prefix.
    ///
    /// # Errors
    /// Reference iteration failed.
    fn refs(&self, prefix: &str) -> Result<Vec<RefValue>, BackendError>;
    /// Return direct object references under a prefix, refusing more than `limit`.
    ///
    /// The default checks [`Self::refs`] after materialization. Production
    /// [`super::Writer`] stops at the first excess reference, counting symbolic
    /// references too, and retains at most `limit` values.
    ///
    /// # Errors
    ///
    /// Returns `repo.resources` on excess references, or an iteration error.
    fn refs_bounded(&self, prefix: &str, limit: usize) -> Result<Vec<RefValue>, BackendError> {
        let values = self.refs(prefix)?;
        if values.len() > limit {
            return Err(support::ref_limit_error(prefix, limit));
        }
        Ok(values)
    }
    /// Apply ordered compare-and-swap edits.
    ///
    /// # Errors
    /// Validation may fail. `repo.ref_prepare` precedes any writes.
    /// `repo.ref_commit` can leave partial writes.
    fn edit_refs(&mut self, edits: &[RefEdit], committer: &Signature) -> Result<(), BackendError>;
    /// Return publication reachability and the configured upstream.
    ///
    /// # Errors
    /// References or history are unreadable.
    fn published(&self, target: &str, branch: &str) -> Result<Published, BackendError>;
    /// Read a blob's exact bytes.
    ///
    /// # Errors
    /// The object is missing, unreadable, or not a blob.
    fn read_blob(&self, oid: &str) -> Result<Vec<u8>, BackendError>;
    /// Read a blob subject to a decoded byte limit.
    ///
    /// The default checks bytes after a custom backend materializes them.
    /// Production [`super::Writer`] checks the object header first.
    ///
    /// # Errors
    /// Returns `repo.resources` when the blob exceeds `limit`, or a read error.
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
    /// The object is missing, unreadable, or not a tree.
    fn read_tree(&self, tree: &str) -> Result<Vec<(String, TreeEntry)>, BackendError>;
    /// Read immediate tree entries subject to a serialized-size limit.
    ///
    /// The default checks materialized entries using Git's encoding (octal
    /// mode, space, name, NUL, binary object id), supporting SHA-1, SHA-256,
    /// and other even-length hex ids. Production [`super::Writer`] checks the
    /// object header before decoding.
    ///
    /// # Errors
    ///
    /// Returns `repo.resources` when the tree exceeds `limit`, or a read error.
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
    /// # Errors
    /// The default returns [`BackendError::Unsupported`].
    fn work_dir(&self) -> Result<PathBuf, BackendError> {
        Err(BackendError::Unsupported {
            operation: "work_dir".to_owned(),
            message: "working-copy access is unsupported by this backend".to_owned(),
        })
    }
    /// Capture the current `HEAD` object and symbolic branch.
    ///
    /// # Errors
    /// The default returns [`BackendError::Unsupported`].
    fn checkout_state(&self) -> Result<CheckoutState, BackendError> {
        Err(BackendError::Unsupported {
            operation: "checkout_state".to_owned(),
            message: "checkout state is unsupported by this backend".to_owned(),
        })
    }
    /// Check out a commit into the repository work-tree.
    ///
    /// # Errors
    /// The default returns [`BackendError::Unsupported`].
    fn checkout(&mut self, _commit: &str) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "checkout".to_owned(),
            message: "working-copy checkout is unsupported by this backend".to_owned(),
        })
    }
    /// Return tracked and untracked paths relative to a commit.
    ///
    /// # Errors
    /// The default returns [`BackendError::Unsupported`].
    fn dirtied_against(&self, _commit: &str) -> Result<Dirty, BackendError> {
        Err(BackendError::Unsupported {
            operation: "dirtied_against".to_owned(),
            message: "working-copy status is unsupported by this backend".to_owned(),
        })
    }
    /// Restore selected tracked paths to a commit.
    ///
    /// # Errors
    /// The default returns [`BackendError::Unsupported`].
    fn restore_tracked(&mut self, _commit: &str, _paths: &[PathBuf]) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "restore_tracked".to_owned(),
            message: "tracked restoration is unsupported by this backend".to_owned(),
        })
    }
    /// Restore the work-tree and original `HEAD` shape.
    ///
    /// # Errors
    /// The default returns [`BackendError::Unsupported`].
    fn restore_checkout(&mut self, _state: &CheckoutState) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "restore_checkout".to_owned(),
            message: "working-copy restoration is unsupported by this backend".to_owned(),
        })
    }
    /// Restore a checkout only when no tracked edits appeared after check cleanup.
    ///
    /// This form preserves concurrent tracked edits found before
    /// checkout recovery. Direct callers that need the legacy cleanup behavior
    /// can continue to use [`Self::restore_checkout`].
    ///
    /// # Errors
    ///
    /// Returns `repo.dirty` when tracked paths changed since check cleanup,
    /// or propagates errors from status inspection or checkout restoration.
    fn restore_checkout_checked(&mut self, state: &CheckoutState) -> Result<(), BackendError> {
        let current = self.checkout_state()?;
        let dirty = self.dirtied_against(&current.head)?;
        if !dirty.tracked.is_empty() {
            return Err(BackendError::new(
                "repo.dirty",
                "refusing checkout restoration with tracked changes",
            ));
        }
        self.restore_checkout(state)
    }
    /// Read the raw check cache note for a tree.
    ///
    /// # Errors
    /// The default returns [`BackendError::Unsupported`].
    fn gate_note(&self, _tree: &str) -> Result<Option<Vec<u8>>, BackendError> {
        Err(BackendError::Unsupported {
            operation: "gate_note".to_owned(),
            message: "backend does not support the check cache".to_owned(),
        })
    }
    /// Replace the raw check cache note for a tree.
    ///
    /// # Errors
    /// The default returns [`BackendError::Unsupported`].
    fn write_gate_note(
        &mut self,
        _tree: &str,
        _note: &[u8],
        _committer: &Signature,
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "write_gate_note".to_owned(),
            message: "backend does not support the check cache".to_owned(),
        })
    }
    /// Take the exclusive repository operation lock.
    ///
    /// # Errors
    /// The default returns [`BackendError::Unsupported`].
    fn acquire_operation_lock(&self) -> Result<OperationLock, BackendError> {
        Err(BackendError::Unsupported {
            operation: "acquire_operation_lock".to_owned(),
            message: "operation locking is unsupported by this backend".to_owned(),
        })
    }
}
