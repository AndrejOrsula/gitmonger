//! Object and reference writing for replay.

mod backend;
mod objects;
mod refs;
mod trees;

use std::collections::BTreeSet;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error as ThisError;

use crate::inspect::{Error as InspectError, GitBackend, Snapshot, TreeDiffBounds, TreeEntry};
use crate::limits::{
    MAX_COMMIT_BYTES, MAX_GIT_STDERR_BYTES, MAX_GIT_STDOUT_BYTES, MAX_PUBLICATION_COMMITS,
    MAX_REMOTE_REFS, MAX_TAG_DEPTH, TREE_DIFF_BOUNDS,
};
use crate::{CheckoutState, Dirty, OperationLock};

/// Selects whether object writes are persisted to the repository.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Storage {
    /// Keep newly written objects in an in-memory overlay.
    Memory,
    /// Write newly created objects to the repository's object database.
    Persistent,
}

/// Selects the commit signing implementation.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SignMode {
    /// Do not add a cryptographic signature.
    Off,
    /// Use gix's native signing implementation.
    Native,
    /// Ask Git's `commit-tree -S` command to sign the commit.
    GitBinary,
}

/// A Git author or committer identity and timestamp.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Signature {
    /// Display name.
    pub name: String,
    /// Email address.
    pub email: String,
    /// Seconds since the Unix epoch.
    pub seconds: i64,
    /// Timezone offset in seconds east of UTC.
    pub offset: i32,
}

/// A decoded commit with stable, owned fields.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CommitRecord {
    /// Commit object id.
    pub oid: String,
    /// Root tree object id.
    pub tree: String,
    /// Parent commit object ids in recorded order.
    pub parents: Vec<String>,
    /// Author identity.
    pub author: Signature,
    /// Committer identity.
    pub committer: Signature,
    /// Exact UTF-8 commit message bytes represented as a string.
    pub message: String,
    /// Extra commit headers, in their recorded order.
    pub extra_headers: Vec<(String, Vec<u8>)>,
}

/// The complete input needed to write a commit object.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CommitSpec {
    /// Root tree object id.
    pub tree: String,
    /// Parent commit object ids in recorded order.
    pub parents: Vec<String>,
    /// Author identity.
    pub author: Signature,
    /// Committer identity.
    pub committer: Signature,
    /// Exact UTF-8 commit message bytes represented as a string.
    pub message: String,
    /// Extra commit headers to retain, in their desired order.
    pub extra_headers: Vec<(String, Vec<u8>)>,
    /// Signing implementation to use.
    pub sign: SignMode,
}

/// One explicit hunk-mode tree edit.
///
/// `bytes` contains the complete resulting blob for `path`, after core has
/// reconstructed the cumulative target hunks. `None` removes the path.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HunkEdit {
    /// Repository-relative path to update.
    pub path: String,
    /// Git regular-file mode, either `0o100644` or `0o100755`.
    pub mode: u32,
    /// Resulting blob bytes, or `None` for an explicit deletion.
    pub bytes: Option<Vec<u8>>,
}

/// Repository state relevant to replay preconditions.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RepoState {
    /// Object id at `HEAD`, if `HEAD` is born.
    pub head: Option<String>,
    /// Full branch reference, or `None` when detached or unborn.
    pub branch: Option<String>,
    /// Whether tracked, index, or non-ignored untracked changes exist.
    pub dirty: bool,
}

/// One direct reference value.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RefValue {
    /// Full reference name.
    pub name: String,
    /// Direct object id.
    pub oid: String,
}

/// One compare-and-swap reference edit.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RefEdit {
    /// Full reference name.
    pub name: String,
    /// Expected old object id. `None` means the reference must not exist.
    pub expected: Option<String>,
    /// New object id, or `None` to delete the reference.
    pub new: Option<String>,
}

/// Publication information for a target commit.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Published {
    /// Direct remote-tracking references whose history contains the target.
    pub remote_refs: Vec<String>,
    /// Configured fetch-direction upstream for the supplied branch.
    pub upstream: Option<String>,
}

/// Errors returned by the writing backend.
#[derive(Debug, ThisError)]
pub enum BackendError {
    /// A read-only inspector error.
    #[error(transparent)]
    Inspect(#[from] InspectError),
    /// A repository could not be opened or queried.
    #[error("{message}")]
    Repository {
        /// Stable repository error code.
        code: String,
        /// Human-readable context.
        message: String,
    },
    /// A revision or object id could not be resolved.
    #[error("{message}")]
    InvalidObject {
        /// Object id or revision supplied by the caller.
        oid: String,
        /// Human-readable context.
        message: String,
    },
    /// A requested path would overwrite content not assigned to the unit.
    #[error("{message}")]
    PathConflict {
        /// Conflicting repository path.
        path: String,
        /// Human-readable context.
        message: String,
    },
    /// A reference edit is invalid or failed its compare-and-swap check.
    #[error("{message}")]
    RefEdit {
        /// Reference name.
        name: String,
        /// Human-readable context.
        message: String,
    },
    /// An operation is unavailable in the selected storage mode.
    #[error("{message}")]
    Unsupported {
        /// Operation name.
        operation: String,
        /// Human-readable context.
        message: String,
    },
    /// A caller supplied an invalid value.
    #[error("{message}")]
    InvalidInput {
        /// Human-readable context.
        message: String,
    },
    /// An operation was rejected by a child process.
    #[error("{message}")]
    Process {
        /// Human-readable context.
        message: String,
    },
    /// A caller-defined typed error from an adjacent backend seam.
    #[error("{message}")]
    Other {
        /// Stable machine-readable code.
        code: String,
        /// Human-readable context.
        message: String,
    },
}

impl BackendError {
    /// Construct a typed backend error for an adjacent seam.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Other {
            code: code.into(),
            message: message.into(),
        }
    }

    /// Construct an unknown-object error for an object id or revision.
    pub fn unknown_object(oid: impl Into<String>, message: impl Into<String>) -> Self {
        Self::InvalidObject {
            oid: oid.into(),
            message: message.into(),
        }
    }

    /// Return the stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Inspect(error) => error.code(),
            Self::Repository { code, .. } | Self::Other { code, .. } => code,
            Self::InvalidObject { .. } => "repo.invalid_object",
            Self::PathConflict { .. } => "replay.path_conflict",
            Self::RefEdit { .. } => "repo.ref_edit",
            Self::Unsupported { .. } => "repo.unsupported",
            Self::InvalidInput { .. } => "repo.invalid_input",
            Self::Process { .. } => "repo.process",
        }
    }

    /// Return the human-readable error message.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Inspect(error) => error.message(),
            Self::Repository { message, .. }
            | Self::InvalidObject { message, .. }
            | Self::PathConflict { message, .. }
            | Self::RefEdit { message, .. }
            | Self::Unsupported { message, .. }
            | Self::InvalidInput { message }
            | Self::Process { message }
            | Self::Other { message, .. } => message,
        }
    }
}

/// The gix-backed writer and read adapter.
#[derive(Debug)]
pub struct Writer {
    /// Repository handle used by adjacent VCS seams.
    pub(crate) repo: gix::Repository,
    /// Object-storage mode selected at open time.
    pub(crate) storage: Storage,
    inspector: GitBackend,
}

fn ref_limit_error(prefix: &str, limit: usize) -> BackendError {
    BackendError::new(
        "repo.resources",
        format!("more than {limit} references exist under `{prefix}`; the limit is {limit}"),
    )
}

fn serialized_tree_entry_bytes(
    tree: &str,
    name: &str,
    entry: &TreeEntry,
) -> Result<usize, BackendError> {
    let oid_bytes = match entry.oid.len() {
        40 if entry.oid.bytes().all(|byte| byte.is_ascii_hexdigit()) => 20,
        64 if entry.oid.bytes().all(|byte| byte.is_ascii_hexdigit()) => 32,
        length
            if length > 0
                && length % 2 == 0
                && entry.oid.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            length / 2
        }
        _ => {
            return Err(BackendError::new(
                "repo.invalid_object",
                format!(
                    "tree `{tree}` entry `{name}` has an invalid object id `{}`",
                    entry.oid
                ),
            ));
        }
    };
    let mut mode = entry.mode;
    let mut mode_bytes = 1usize;
    while mode >= 8 {
        mode /= 8;
        mode_bytes = mode_bytes
            .checked_add(1)
            .ok_or_else(|| BackendError::new("repo.resources", "tree mode size overflowed"))?;
    }
    mode_bytes
        .checked_add(1)
        .and_then(|bytes| bytes.checked_add(name.len()))
        .and_then(|bytes| bytes.checked_add(1))
        .and_then(|bytes| bytes.checked_add(oid_bytes))
        .ok_or_else(|| {
            BackendError::new(
                "repo.resources",
                format!("tree `{tree}` entry accounting overflowed"),
            )
        })
}

fn resource_error(message: impl Into<String>) -> BackendError {
    BackendError::new("repo.resources", message)
}

/// Whether `name` is a commit signature header, `gpgsig` or `gpgsig-sha256`,
/// compared ASCII case-insensitively as core compares it.
///
/// Every write path that drops, admits, counts or compares signature headers
/// uses this one predicate, so a mixed-case name from decoded source headers
/// or [`CommitSpec::extra_headers`] is never kept beside a fresh signature.
fn is_signature_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("gpgsig") || name.eq_ignore_ascii_case("gpgsig-sha256")
}

/// Reject a commit whose known text alone exceeds [`MAX_COMMIT_BYTES`], before
/// it is copied into a commit object, serialized or handed to a signer.
fn ensure_commit_input(spec: &CommitSpec) -> Result<(), BackendError> {
    let identities = [&spec.author, &spec.committer]
        .into_iter()
        .flat_map(|identity| [identity.name.len(), identity.email.len()]);
    let headers = spec
        .extra_headers
        .iter()
        .filter(|(name, _)| !is_signature_header(name))
        .flat_map(|(name, value)| [name.len(), value.len()]);
    let bytes = std::iter::once(spec.message.len())
        .chain(identities)
        .chain(headers)
        .fold(0_u64, |total, length| {
            total.saturating_add(u64::try_from(length).unwrap_or(u64::MAX))
        });
    if bytes > MAX_COMMIT_BYTES {
        return Err(resource_error(format!(
            "commit message, identities and headers have {bytes} bytes; limit is {MAX_COMMIT_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Reject a serialized commit payload that the read side's
/// [`MAX_COMMIT_BYTES`] header check would refuse.
fn ensure_commit_bytes(commit: &gix::objs::Commit, what: &str) -> Result<(), BackendError> {
    let bytes = gix::objs::WriteTo::size(commit);
    if bytes > MAX_COMMIT_BYTES {
        return Err(resource_error(format!(
            "{what} has {bytes} bytes; limit is {MAX_COMMIT_BYTES} bytes"
        )));
    }
    Ok(())
}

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
    /// custom backend materializes them. Production [`Writer`] overrides this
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
            return Err(ref_limit_error(prefix, limit));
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
    /// [`Writer`] overrides this method to check the object header before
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
    /// object ids are supported. Production [`Writer`] overrides this method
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
            let entry_bytes = serialized_tree_entry_bytes(tree, name, entry)?;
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

impl Writer {
    /// Open `path` for object and reference operations.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error when the path cannot be opened as a Git
    /// repository or its read-only inspector cannot be initialized.
    pub fn open(path: &Path, storage: Storage) -> Result<Self, BackendError> {
        // Keep user signing/identity configuration, but bind repository state
        // to the discovered paths instead of ambient object/index/namespace
        // overrides. Git subprocesses use the corresponding redirect filter.
        let mut permissions = gix::open::Permissions::default();
        let isolated = gix::open::Permissions::isolated();
        permissions.env.objects = isolated.env.objects;
        permissions.env.git_prefix = isolated.env.git_prefix;
        let options = gix::open::Options::default().permissions(permissions);
        let repository =
            gix::discover_opts(path, gix::discover::upwards::Options::default(), options).map_err(
                |source| BackendError::Repository {
                    code: "repo.no_repository".to_owned(),
                    message: format!("could not open repository `{}`: {source}", path.display()),
                },
            )?;
        let repository = match storage {
            Storage::Memory => repository.with_object_memory(),
            Storage::Persistent => repository,
        };
        let inspector = GitBackend::open(path).map_err(BackendError::Inspect)?;
        Ok(Self {
            repo: repository,
            storage,
            inspector,
        })
    }

    /// Return a Git command bound to this repository and protected from Git env redirects.
    pub(crate) fn git_command(&self) -> Command {
        crate::git_command::repository(self.repo.git_dir(), self.repo.workdir())
    }

    fn reject_memory(&self, operation: &str) -> Result<(), BackendError> {
        if self.storage == Storage::Memory {
            return Err(BackendError::Unsupported {
                operation: operation.to_owned(),
                message: format!("{operation} is unavailable in memory storage"),
            });
        }
        Ok(())
    }

    fn object_id(value: &str) -> Result<gix::ObjectId, BackendError> {
        gix::ObjectId::from_hex(value.as_bytes()).map_err(|source| BackendError::InvalidObject {
            oid: value.to_owned(),
            message: format!("invalid object id `{value}`: {source}"),
        })
    }

    fn resolve_commit_id(&self, revision: &str) -> Result<gix::ObjectId, BackendError> {
        if revision.is_empty() {
            return Err(BackendError::InvalidInput {
                message: "revision is empty".to_owned(),
            });
        }
        let mut id = if let Ok(full_id) = gix::ObjectId::from_hex(revision.as_bytes()) {
            if self.repo.has_object(full_id) {
                full_id
            } else {
                self.repo
                    .rev_parse_single(revision)
                    .map_err(|source| BackendError::InvalidObject {
                        oid: revision.to_owned(),
                        message: format!("revision `{revision}` could not be resolved: {source}"),
                    })?
                    .detach()
            }
        } else {
            self.repo
                .rev_parse_single(revision)
                .map_err(|source| BackendError::InvalidObject {
                    oid: revision.to_owned(),
                    message: format!("revision `{revision}` could not be resolved: {source}"),
                })?
                .detach()
        };
        // Check each object header before loading it. Generic object peeling
        // materializes the final commit, which is too early for a size guard.
        for depth in 0..=MAX_TAG_DEPTH {
            let header =
                self.repo
                    .find_header(id)
                    .map_err(|source| BackendError::InvalidObject {
                        oid: revision.to_owned(),
                        message: format!(
                            "revision `{revision}` header could not be read: {source}"
                        ),
                    })?;
            if header.size() > MAX_COMMIT_BYTES {
                return Err(BackendError::new(
                    "repo.resources",
                    format!(
                        "commit or tag `{id}` has {} bytes; limit is {MAX_COMMIT_BYTES} bytes",
                        header.size()
                    ),
                ));
            }
            match header.kind() {
                gix::objs::Kind::Commit => return Ok(id),
                gix::objs::Kind::Tag if depth < MAX_TAG_DEPTH => {
                    let tag =
                        self.repo
                            .find_tag(id)
                            .map_err(|source| BackendError::InvalidObject {
                                oid: revision.to_owned(),
                                message: format!("tag `{id}` could not be read: {source}"),
                            })?;
                    id = tag
                        .target_id()
                        .map_err(|source| BackendError::InvalidObject {
                            oid: revision.to_owned(),
                            message: format!("tag `{id}` target could not be read: {source}"),
                        })?
                        .detach();
                }
                gix::objs::Kind::Tag => {
                    return Err(BackendError::new(
                        "repo.resources",
                        "tag chain exceeds 64 objects",
                    ));
                }
                kind => {
                    return Err(BackendError::InvalidObject {
                        oid: revision.to_owned(),
                        message: format!("revision `{revision}` is {kind}, expected commit or tag"),
                    });
                }
            }
        }
        Err(BackendError::new(
            "repo.resources",
            "tag chain exceeds 64 objects",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::backend::parse_signature_status;
    use super::{
        CommitSpec, RefValue, SignMode, Storage, TreeDiffBounds, TreeEntry, VcsBackend, Writer,
        is_signature_header, serialized_tree_entry_bytes,
    };
    use gitmonger_fixtures::{GitRepository, skip_without_host_tool};
    use std::collections::BTreeSet;
    use std::error::Error;
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    #[test]
    fn indexed_overlap_matches_the_pairwise_definition() {
        let universe = [
            "a", "a/b", "a/b/c", "a/bc", "a-b", "a.b", "a0", "ab", "ab/c", "b", "b/a", "a/b-c",
        ];
        let mut members = BTreeSet::new();
        for mask in 0u32..(1 << 6) {
            members.clear();
            for (bit, path) in universe.iter().enumerate().take(6) {
                if mask & (1 << bit) != 0 {
                    members.insert((*path).to_owned());
                }
            }
            for probe in universe {
                let expected = members
                    .iter()
                    .any(|member| Writer::paths_overlap(member, probe));
                assert_eq!(
                    Writer::overlaps_any(&members, probe),
                    expected,
                    "{probe} against {members:?}"
                );
            }
        }
    }

    #[test]
    fn indexed_overlap_handles_the_plan_assignment_cap() {
        // Core caps one plan at 1,000,000 path and hunk assignments.
        let limit = 1_000_000;
        let members = (0..limit)
            .map(|index| format!("dir{}/file{index}", index % 997))
            .collect::<BTreeSet<_>>();
        let mut overlapping = 0usize;
        for index in 0..limit {
            let probe = format!("dir{}/file{index}/inner", index % 997);
            overlapping += usize::from(Writer::overlaps_any(&members, &probe));
        }
        assert_eq!(overlapping, limit);
        assert!(Writer::overlaps_any(&members, "dir5"));
        assert!(!Writer::overlaps_any(&members, "dir5/file"));
        assert!(!Writer::overlaps_any(&members, "dir997"));
    }

    #[test]
    fn gix_and_git_subprocesses_read_the_same_config_sources() {
        if std::env::var_os("GITMONGER_SIGNING_CHILD").is_some() {
            let result = signing_config_child();
            assert!(result.is_ok(), "{result:?}");
            return;
        }
        if skip_without_host_tool(
            "gix_and_git_subprocesses_read_the_same_config_sources",
            &["ssh-keygen"],
        ) {
            return;
        }

        let result = (|| -> Result<(), Box<dyn Error>> {
            let repository = GitRepository::new()?;
            repository.write_file("file.txt", b"base\n")?;
            repository.add_all()?;
            let source = repository.commit_at("source", 1_700_000_000)?;

            let home = tempdir()?;
            let key = home.path().join("signing-key");
            let generated = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(&key)
                .output()?;
            if !generated.status.success() {
                return Err(format!(
                    "ssh-keygen failed: {}",
                    String::from_utf8_lossy(&generated.stderr)
                )
                .into());
            }
            let public_key = fs::read_to_string(key.with_extension("pub"))?;
            let allowed = home.path().join("allowed-signers");
            fs::write(
                &allowed,
                format!("fixture@gitmonger.invalid namespaces=\"git\" {public_key}"),
            )?;
            let global_config = home.path().join("global.gitconfig");
            for (key_name, value) in [
                ("gitmonger.probe", "global"),
                ("commit.gpgSign", "true"),
                ("gpg.format", "ssh"),
                (
                    "user.signingKey",
                    key.to_str().ok_or("key path is not UTF-8")?,
                ),
                (
                    "gpg.ssh.allowedSignersFile",
                    allowed
                        .to_str()
                        .ok_or("allowed-signers path is not UTF-8")?,
                ),
            ] {
                let configured = Command::new("git")
                    .args(["config", "--file"])
                    .arg(&global_config)
                    .arg(key_name)
                    .arg(value)
                    .output()?;
                if !configured.status.success() {
                    return Err(format!(
                        "git config failed: {}",
                        String::from_utf8_lossy(&configured.stderr)
                    )
                    .into());
                }
            }
            let repository_path = repository
                .path()
                .to_str()
                .ok_or("repository path is not UTF-8")?;
            let source = source.as_str();
            run_signing_config_child(repository_path, source, home.path(), &key, &allowed, None)?;
            run_signing_config_child(
                repository_path,
                source,
                home.path(),
                &key,
                &allowed,
                Some(&global_config),
            )?;
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    fn run_signing_config_child(
        repository: &str,
        source: &str,
        home: &std::path::Path,
        key: &std::path::Path,
        allowed: &std::path::Path,
        global_config: Option<&std::path::Path>,
    ) -> Result<(), Box<dyn Error>> {
        let key_path = key.to_str().ok_or("key path is not UTF-8")?;
        let allowed_path = allowed
            .to_str()
            .ok_or("allowed-signers path is not UTF-8")?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                "write::tests::gix_and_git_subprocesses_read_the_same_config_sources",
                "--nocapture",
            ])
            .env("GITMONGER_SIGNING_CHILD", "1")
            .env("GITMONGER_SIGNING_REPOSITORY", repository)
            .env("GITMONGER_SIGNING_SOURCE", source)
            .env(
                "GITMONGER_SIGNING_SOURCE_KIND",
                if global_config.is_some() {
                    "global"
                } else {
                    "indexed"
                },
            )
            // No user configuration file: HOME and XDG hold none.
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .env_remove("GIT_CONFIG_PARAMETERS");
        if let Some(global_config) = global_config {
            command
                .env("GIT_CONFIG_GLOBAL", global_config)
                .env("GIT_CONFIG_COUNT", "0");
            for index in 0..5 {
                command
                    .env_remove(format!("GIT_CONFIG_KEY_{index}"))
                    .env_remove(format!("GIT_CONFIG_VALUE_{index}"));
            }
        } else {
            command
                .env_remove("GIT_CONFIG_GLOBAL")
                .env("GIT_CONFIG_COUNT", "5")
                .env("GIT_CONFIG_KEY_0", "commit.gpgSign")
                .env("GIT_CONFIG_VALUE_0", "true")
                .env("GIT_CONFIG_KEY_1", "gpg.format")
                .env("GIT_CONFIG_VALUE_1", "ssh")
                .env("GIT_CONFIG_KEY_2", "user.signingKey")
                .env("GIT_CONFIG_VALUE_2", key_path)
                .env("GIT_CONFIG_KEY_3", "gpg.ssh.allowedSignersFile")
                .env("GIT_CONFIG_VALUE_3", allowed_path)
                .env("GIT_CONFIG_KEY_4", "gitmonger.probe")
                .env("GIT_CONFIG_VALUE_4", "indexed");
        }
        let child = command.output()?;
        if !child.status.success() || !child.stdout.windows(8).any(|line| line == b"1 passed") {
            return Err(format!(
                "signing child did not run exactly one passing test: {}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            )
            .into());
        }
        Ok(())
    }

    fn signing_config_child() -> Result<(), Box<dyn Error>> {
        let path = std::env::var("GITMONGER_SIGNING_REPOSITORY")?;
        let source_oid = std::env::var("GITMONGER_SIGNING_SOURCE")?;
        let mut writer = Writer::open(std::path::Path::new(&path), Storage::Persistent)?;
        let source_kind = std::env::var("GITMONGER_SIGNING_SOURCE_KIND")?;
        // `gitmonger.probe` is set only by the configuration source under test,
        // so it shows which sources each reader honored.
        let library_view = writer
            .repo
            .config_snapshot()
            .string("gitmonger.probe")
            .map(|value| value.to_string());
        let subprocess_view = writer
            .git_command()
            .args(["config", "--get", "gitmonger.probe"])
            .output()?;
        let subprocess_view = subprocess_view.status.success().then(|| {
            String::from_utf8_lossy(&subprocess_view.stdout)
                .trim_end()
                .to_owned()
        });
        if library_view != subprocess_view {
            return Err(
                format!("gix read {library_view:?} but Git read {subprocess_view:?}").into(),
            );
        }
        let signing_default = writer.signing_default()?;
        if source_kind == "global" {
            // gix ignores GIT_CONFIG_GLOBAL under the redirect isolation, and
            // Git subprocesses no longer see it either.
            if library_view.is_some() || signing_default {
                return Err("GIT_CONFIG_GLOBAL was honored".into());
            }
            return Ok(());
        }
        if library_view.as_deref() != Some("indexed") || !signing_default {
            return Err("indexed commit.gpgSign config was ignored".into());
        }
        let source = writer.read_commit(&source_oid)?;
        for mode in [SignMode::Native, SignMode::GitBinary] {
            let oid = writer.commit(&CommitSpec {
                tree: source.tree.clone(),
                parents: vec![source.oid.clone()],
                author: source.author.clone(),
                committer: source.committer.clone(),
                message: "custom config source signing test\n".to_owned(),
                extra_headers: Vec::new(),
                sign: mode,
            })?;
            let status = writer.signature_state(&oid)?;
            if status != 'G' {
                return Err(format!("signed commit verification returned {status:?}").into());
            }
        }
        Ok(())
    }

    #[test]
    fn signature_status_accepts_only_one_documented_code_with_a_line_terminator() {
        for status in b"GBUXYREN" {
            assert_eq!(
                parse_signature_status(&[*status, b'\n']),
                Some(char::from(*status))
            );
            assert_eq!(
                parse_signature_status(&[*status, b'\r', b'\n']),
                Some(char::from(*status))
            );
        }
    }

    #[test]
    fn signature_status_rejects_display_text_unknown_codes_and_extra_records() {
        for output in [
            b"".as_slice(),
            b"G",
            b" G\n",
            b"G \n",
            b"G\n\n",
            b"G\nU\n",
            b"?\n",
            b"g\n",
            b"\xff\n",
            b"Good \"git\" signature\nNo principal matched.\nU\n",
            b"gpg: Good signature\nG\n",
            b"\x1b[32mG\x1b[0m\n",
        ] {
            assert_eq!(parse_signature_status(output), None, "{output:?}");
        }
    }

    #[test]
    fn leaf_collection_bounds_tree_bytes_entries_and_path_text() {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("dir/a.txt", b"a\n")
            .expect("first leaf");
        repository
            .write_file("dir/sub/b.txt", b"b\n")
            .expect("nested leaf");
        repository.add_all().expect("stage");
        let head = repository.commit_at("tree", 1_700_000_000).expect("commit");
        let dir = repository.rev_parse(&format!("{head}:dir")).expect("dir");
        let sub = repository
            .rev_parse(&format!("{head}:dir/sub"))
            .expect("sub");
        let size = |tree: &str| -> u64 {
            repository
                .git(&["cat-file", "-s", tree])
                .expect("tree size")
                .trim()
                .parse()
                .expect("decimal size")
        };
        let (dir_bytes, sub_bytes) = (size(&dir), size(&sub));
        let writer = Writer::open(repository.path(), Storage::Memory).expect("writer");
        let dir = Writer::object_id(&dir).expect("dir id");
        // Two trees; entries `a.txt`, `sub` and `sub/b.txt`; path text for the
        // root prefix, `dir/sub`, `dir/a.txt` and `dir/sub/b.txt`.
        let exact = TreeDiffBounds {
            object_bytes: dir_bytes.max(sub_bytes),
            total_bytes: dir_bytes + sub_bytes,
            visits: 3,
            path_bytes: 3 + 7 + 9 + 13,
        };
        let mut leaves = Vec::new();
        writer
            .collect_leaves_bounded(dir, "dir", &mut leaves, exact)
            .expect("bounds are inclusive");
        assert_eq!(leaves, ["dir/a.txt", "dir/sub/b.txt"]);
        for (bounds, expected) in [
            (
                TreeDiffBounds {
                    object_bytes: exact.object_bytes - 1,
                    ..exact
                },
                format!(
                    "with {} bytes; limit is {} bytes",
                    exact.object_bytes,
                    exact.object_bytes - 1
                ),
            ),
            (
                TreeDiffBounds {
                    total_bytes: exact.total_bytes - 1,
                    ..exact
                },
                format!("exceed {} bytes of tree objects", exact.total_bytes - 1),
            ),
            (
                TreeDiffBounds { visits: 2, ..exact },
                "exceed 2 tree entries".to_owned(),
            ),
            (
                TreeDiffBounds {
                    path_bytes: exact.path_bytes - 1,
                    ..exact
                },
                format!("exceed {} bytes of path text", exact.path_bytes - 1),
            ),
            (
                TreeDiffBounds {
                    path_bytes: 2,
                    ..exact
                },
                "exceed 2 bytes of path text".to_owned(),
            ),
        ] {
            let mut leaves = Vec::new();
            let error = writer
                .collect_leaves_bounded(dir, "dir", &mut leaves, bounds)
                .expect_err(&expected);
            assert_eq!(error.code(), "repo.resources", "{error}");
            assert!(
                error.message().starts_with("leaves below `dir` "),
                "{error}"
            );
            assert!(error.message().ends_with(&expected), "{error}");
        }
    }

    #[test]
    fn written_tree_check_bounds_only_the_trees_an_edit_wrote() {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("dir/a.txt", b"a\n")
            .expect("base leaf");
        for index in 0..10 {
            repository
                .write_file(format!("big/f{index}.txt"), b"f\n")
                .expect("untouched leaf");
        }
        repository.add_all().expect("stage base");
        let base = repository.commit_at("base", 1_700_000_000).expect("base");
        repository
            .write_file("dir/b.txt", b"b\n")
            .expect("added leaf");
        repository
            .write_file("dir/sub/c.txt", b"c\n")
            .expect("nested leaf");
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("target", 1_700_000_001)
            .expect("target");
        let tree_of = |commit: &str| {
            repository
                .rev_parse(&format!("{commit}^{{tree}}"))
                .expect("tree")
        };
        let mut writer = Writer::open(repository.path(), Storage::Memory).expect("writer");
        let paths = ["dir/b.txt".to_owned(), "dir/sub/c.txt".to_owned()];
        let written = writer
            .build_tree(&tree_of(&base), &tree_of(&target), &paths)
            .expect("replay tree");
        assert_eq!(written, tree_of(&target));
        let size = |tree: &str| -> u64 {
            repository
                .git(&["cat-file", "-s", tree])
                .expect("tree size")
                .trim()
                .parse()
                .expect("decimal size")
        };
        let root_bytes = size(&written);
        let dir_bytes = size(&format!("{written}:dir"));
        let sub_bytes = size(&format!("{written}:dir/sub"));
        let big_bytes = size(&format!("{written}:big"));
        // The edit wrote the root, `dir` and `dir/sub`, with entries `big` and
        // `dir`, `a.txt`, `b.txt` and `sub`, and `c.txt`; `big` is larger than
        // any of them and stays unread.
        let exact = TreeDiffBounds {
            object_bytes: root_bytes.max(dir_bytes).max(sub_bytes),
            total_bytes: root_bytes + dir_bytes + sub_bytes,
            visits: 6,
            path_bytes: 0,
        };
        assert!(big_bytes > exact.object_bytes);
        let root = Writer::object_id(&written).expect("root id");
        let paths = paths.iter().map(String::as_str);
        writer
            .ensure_written_trees_bounded(root, paths.clone(), exact)
            .expect("bounds are inclusive");
        assert_eq!(dir_bytes, exact.object_bytes);
        for (bounds, expected) in [
            (
                TreeDiffBounds {
                    object_bytes: root_bytes - 1,
                    ..exact
                },
                format!(
                    "written root tree has {root_bytes} bytes; limit is {} bytes",
                    root_bytes - 1
                ),
            ),
            (
                TreeDiffBounds {
                    object_bytes: dir_bytes - 1,
                    ..exact
                },
                format!(
                    "written tree `dir` has {dir_bytes} bytes; limit is {} bytes",
                    dir_bytes - 1
                ),
            ),
            (
                TreeDiffBounds {
                    total_bytes: exact.total_bytes - 1,
                    ..exact
                },
                format!(
                    "written trees exceed {} bytes of tree objects",
                    exact.total_bytes - 1
                ),
            ),
            (
                TreeDiffBounds { visits: 5, ..exact },
                "written trees exceed 5 tree entries".to_owned(),
            ),
        ] {
            let error = writer
                .ensure_written_trees_bounded(root, paths.clone(), bounds)
                .expect_err(&expected);
            assert_eq!(error.code(), "repo.resources", "{error}");
            assert_eq!(error.message(), expected);
        }
    }

    #[test]
    fn serialized_tree_entry_size_supports_sha1_sha256_and_custom_hex() {
        let sha1 = TreeEntry {
            oid: "a".repeat(40),
            mode: 0o100_644,
        };
        let sha256 = TreeEntry {
            oid: "b".repeat(64),
            mode: 0o100_644,
        };
        let custom = TreeEntry {
            oid: "c".repeat(48),
            mode: 0o100_644,
        };
        assert_eq!(
            serialized_tree_entry_bytes("tree", "a", &sha1).expect("SHA-1 size"),
            29
        );
        assert_eq!(
            serialized_tree_entry_bytes("tree", "a", &sha256).expect("SHA-256 size"),
            41
        );
        assert_eq!(
            serialized_tree_entry_bytes("tree", "a", &custom).expect("custom size"),
            33
        );
    }

    #[test]
    fn signature_headers_match_ascii_case_insensitively() {
        for name in [
            "gpgsig",
            "GPGSIG",
            "GpgSig",
            "gpgsig-sha256",
            "GpgSig-SHA256",
        ] {
            assert!(is_signature_header(name), "{name}");
        }
        for name in [
            "",
            "gpgsi",
            "gpgsig-sha1",
            "gpgsig ",
            "mergetag",
            "encoding",
        ] {
            assert!(!is_signature_header(name), "{name}");
        }
    }

    /// Write a commit with `parents` whose committer time is `seconds`.
    fn dated_commit(writer: &Writer, parents: &[gix::ObjectId], seconds: i64) -> gix::ObjectId {
        let signature = gix::actor::Signature {
            name: "Fixture".into(),
            email: "fixture@example.invalid".into(),
            time: gix::date::Time { seconds, offset: 0 },
        };
        writer
            .repo
            .write_object(gix::objs::Commit {
                tree: gix::ObjectId::empty_tree(writer.repo.object_hash()),
                parents: parents.iter().copied().collect(),
                author: signature.clone(),
                committer: signature,
                encoding: None,
                message: format!("commit at {seconds}\n").into(),
                extra_headers: Vec::new(),
            })
            .expect("commit")
            .detach()
    }

    fn remote_refs(tips: &[gix::ObjectId]) -> Vec<RefValue> {
        tips.iter()
            .enumerate()
            .map(|(index, tip)| RefValue {
                name: format!("refs/remotes/origin/r{index:02}"),
                oid: tip.to_string(),
            })
            .collect()
    }

    #[test]
    fn publication_search_matches_reachability_under_clock_skew() {
        let repository = GitRepository::new().expect("repository");
        let writer = Writer::open(repository.path(), Storage::Memory).expect("writer");
        // A deterministic DAG of 80 commits with up to three parents each and
        // committer times that often run backwards along an edge.
        let mut state = 0x9e37_79b9_u64;
        let mut next = |bound: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(state >> 33).expect("31-bit value") % bound
        };
        let mut commits = Vec::new();
        let mut ancestors: Vec<BTreeSet<usize>> = Vec::new();
        for index in 0..80 {
            let mut parents = BTreeSet::new();
            if index > 0 {
                for _ in 0..=next(3) {
                    parents.insert(index - 1 - next(index.min(12)));
                }
            }
            let mut history = BTreeSet::new();
            for parent in &parents {
                history.insert(*parent);
                history.extend(ancestors[*parent].iter().copied());
            }
            let parent_ids = parents
                .iter()
                .map(|parent| commits[*parent])
                .collect::<Vec<_>>();
            let seconds = 1_700_000_000 + i64::try_from(next(1_000)).expect("small time");
            commits.push(dated_commit(&writer, &parent_ids, seconds));
            ancestors.push(history);
        }
        let tip_indices = [79, 77, 70, 64, 50, 41, 33, 20, 9, 0];
        let tips = tip_indices.map(|index| commits[index]);
        for (target, id) in commits.iter().enumerate() {
            let expected = tip_indices
                .iter()
                .enumerate()
                .filter(|(_, tip)| **tip == target || ancestors[**tip].contains(&target))
                .map(|(order, _)| format!("refs/remotes/origin/r{order:02}"))
                .collect::<Vec<_>>();
            let actual = writer
                .remote_refs_containing(*id, remote_refs(&tips), 10_000)
                .expect("publication search");
            assert_eq!(actual, expected, "target c{target}");
        }
    }

    #[test]
    fn publication_walk_stops_near_the_target_and_fails_closed() {
        let repository = GitRepository::new().expect("repository");
        let writer = Writer::open(repository.path(), Storage::Memory).expect("writer");
        let mut chain = vec![dated_commit(&writer, &[], 1_700_000_000)];
        for index in 1..300 {
            let parent = chain[index - 1];
            chain.push(dated_commit(
                &writer,
                &[parent],
                1_700_000_000 + i64::try_from(index).expect("small index"),
            ));
        }
        let local = dated_commit(&writer, &[chain[299]], 1_700_001_000);
        let main = remote_refs(&[chain[299]]);

        // The remote tip is the target's parent: one commit decides it.
        assert_eq!(
            writer
                .remote_refs_containing(local, main.clone(), 1)
                .expect("one commit fits"),
            [] as [String; 0]
        );
        // A published target is found by walking down to it, not to the root.
        assert_eq!(
            writer
                .remote_refs_containing(chain[250], main.clone(), 60)
                .expect("the walk to the target fits"),
            ["refs/remotes/origin/r00"]
        );
        // A tip that left the main line at its root commit leaves the
        // target's whole ancestry to mark; a bound below it refuses instead
        // of reporting the target unpublished.
        let fork = dated_commit(&writer, &[chain[0]], 1_700_002_000);
        let both = remote_refs(&[chain[299], fork]);
        assert_eq!(
            writer
                .remote_refs_containing(local, both.clone(), 400)
                .expect("the whole history fits"),
            [] as [String; 0]
        );
        let error = writer
            .remote_refs_containing(local, both, 100)
            .expect_err("an incomplete walk must not report unpublished");
        assert_eq!(error.code(), "repo.resources");
        assert_eq!(
            error.message(),
            "the publication check exceeds 100 commits of history under `refs/remotes/`; it \
             cannot prove the target unpublished"
        );
        assert_eq!(
            writer
                .remote_refs_containing(chain[299], main, 1)
                .expect("a tip equal to the target marks only its parent"),
            ["refs/remotes/origin/r00"]
        );
    }

    #[test]
    fn serialized_tree_entry_size_rejects_unknown_object_id_encoding() {
        let entry = TreeEntry {
            oid: "odd".to_owned(),
            mode: 0o100_644,
        };
        let error = serialized_tree_entry_bytes("tree", "a", &entry).expect_err("invalid OID");
        assert_eq!(error.code(), "repo.invalid_object");
    }
}
