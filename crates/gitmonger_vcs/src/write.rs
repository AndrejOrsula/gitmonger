//! Object and reference writing for replay.

use std::collections::BTreeSet;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error as ThisError;

use crate::inspect::{Error as InspectError, GitBackend, Snapshot, TreeDiffBounds, TreeEntry};
use crate::limits::{
    MAX_COMMIT_BYTES, MAX_GIT_STDERR_BYTES, MAX_GIT_STDOUT_BYTES, MAX_TAG_DEPTH, TREE_DIFF_BOUNDS,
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

/// Reject a commit whose known text alone exceeds [`MAX_COMMIT_BYTES`], before
/// it is copied into a commit object, serialized or handed to a signer.
fn ensure_commit_input(spec: &CommitSpec) -> Result<(), BackendError> {
    let identities = [&spec.author, &spec.committer]
        .into_iter()
        .flat_map(|identity| [identity.name.len(), identity.email.len()]);
    let headers = spec
        .extra_headers
        .iter()
        .filter(|(name, _)| name != "gpgsig" && name != "gpgsig-sha256")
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

    /// Read a commit by a hexadecimal object-id prefix that has exactly one
    /// match in this repository's object store.
    ///
    /// This deliberately ignores references and revision-disambiguation
    /// configuration. It does not peel annotated tags.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error when `prefix` is malformed, does not
    /// identify exactly one commit object, or that commit cannot be read.
    pub fn read_commit_prefix(&self, prefix: &str) -> Result<CommitRecord, BackendError> {
        let oid_hex_len = self.repo.object_hash().len_in_hex();
        if !(gix::hash::Prefix::MIN_HEX_LEN..=oid_hex_len).contains(&prefix.len())
            || !prefix.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(BackendError::InvalidInput {
                message: format!(
                    "invalid hexadecimal object-id prefix (expected {}..={oid_hex_len} hexadecimal digits)",
                    gix::hash::Prefix::MIN_HEX_LEN
                ),
            });
        }
        let mut full_hex = [b'0'; gix::hash::Kind::longest().len_in_hex()];
        let prefix_end =
            full_hex
                .get_mut(..prefix.len())
                .ok_or_else(|| BackendError::InvalidInput {
                    message: format!("object-id prefix `{prefix}` is too long"),
                })?;
        prefix_end.copy_from_slice(prefix.as_bytes());
        let oid_hex = full_hex
            .get(..oid_hex_len)
            .ok_or_else(|| BackendError::InvalidInput {
                message: format!("repository object-id length {oid_hex_len} is unsupported"),
            })?;
        let oid =
            gix::ObjectId::from_hex(oid_hex).map_err(|source| BackendError::InvalidInput {
                message: format!("invalid hexadecimal object-id prefix `{prefix}`: {source}"),
            })?;
        let parsed = gix::hash::Prefix::new(&oid, prefix.len()).map_err(|source| {
            BackendError::InvalidInput {
                message: format!("invalid hexadecimal object-id prefix `{prefix}`: {source}"),
            }
        })?;
        let id = self
            .repo
            .objects
            .lookup_prefix(parsed, None)
            .map_err(|source| BackendError::Repository {
                code: "repo.object_prefix".to_owned(),
                message: format!("could not look up object-id prefix `{prefix}`: {source}"),
            })?
            .ok_or_else(|| BackendError::InvalidObject {
                oid: prefix.to_owned(),
                message: format!("object-id prefix `{prefix}` did not match an object"),
            })?
            .map_err(|()| {
                BackendError::new(
                    "repo.ambiguous_object",
                    format!("object-id prefix `{prefix}` matches multiple objects"),
                )
            })?;
        let header = self
            .repo
            .find_header(id)
            .map_err(|source| BackendError::InvalidObject {
                oid: id.to_string(),
                message: format!("could not read object header for `{id}`: {source}"),
            })?;
        if header.kind() != gix::objs::Kind::Commit {
            return Err(BackendError::InvalidObject {
                oid: id.to_string(),
                message: format!("object `{id}` is {}, expected commit", header.kind()),
            });
        }
        if header.size() > MAX_COMMIT_BYTES {
            return Err(BackendError::new(
                "repo.resources",
                format!(
                    "commit `{id}` has {} bytes; limit is {MAX_COMMIT_BYTES} bytes",
                    header.size()
                ),
            ));
        }
        self.read_commit(&id.to_string())
    }

    /// Read a blob only when its decoded size is within `limit` bytes.
    ///
    /// The object header is inspected before the blob is materialized, so a
    /// caller can reject oversized source without allocating its contents.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error when the object id is invalid, the object
    /// is not a blob, its size exceeds `limit`, or the blob cannot be read.
    pub fn read_blob_bounded(&self, oid: &str, limit: usize) -> Result<Vec<u8>, BackendError> {
        let oid_value = Self::object_id(oid)?;
        let header =
            self.repo
                .find_header(oid_value)
                .map_err(|source| BackendError::InvalidObject {
                    oid: oid.to_owned(),
                    message: format!("could not read blob header `{oid}`: {source}"),
                })?;
        if header.kind() != gix::objs::Kind::Blob {
            return Err(BackendError::InvalidObject {
                oid: oid.to_owned(),
                message: format!("object `{oid}` is {}, expected blob", header.kind()),
            });
        }
        let size = usize::try_from(header.size()).map_err(|_| {
            BackendError::new(
                "repo.resources",
                format!("blob `{oid}` exceeds addressable memory"),
            )
        })?;
        if size > limit {
            return Err(BackendError::new(
                "repo.resources",
                format!("blob `{oid}` has {size} bytes; limit is {limit} bytes"),
            ));
        }
        let mut blob =
            self.repo
                .find_blob(oid_value)
                .map_err(|source| BackendError::InvalidObject {
                    oid: oid.to_owned(),
                    message: format!("could not read blob `{oid}`: {source}"),
                })?;
        Ok(blob.take_data())
    }

    /// Read immediate tree entries only when the tree object is within
    /// `limit` bytes. The object header is inspected before decoding, so an
    /// oversized or malformed tree cannot force a large decode first.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error when the object id is invalid, the object
    /// is not a tree, its size exceeds `limit`, or the tree cannot be read.
    pub fn read_tree_bounded(
        &self,
        tree: &str,
        limit: usize,
    ) -> Result<Vec<(String, TreeEntry)>, BackendError> {
        let tree_id = Self::object_id(tree)?;
        let header =
            self.repo
                .find_header(tree_id)
                .map_err(|source| BackendError::InvalidObject {
                    oid: tree.to_owned(),
                    message: format!("could not read tree header `{tree}`: {source}"),
                })?;
        if header.kind() != gix::objs::Kind::Tree {
            return Err(BackendError::InvalidObject {
                oid: tree.to_owned(),
                message: format!("object `{tree}` is {}, expected tree", header.kind()),
            });
        }
        let size = usize::try_from(header.size()).map_err(|_| {
            BackendError::new(
                "repo.resources",
                format!("tree `{tree}` exceeds addressable memory"),
            )
        })?;
        if size > limit {
            return Err(BackendError::new(
                "repo.resources",
                format!("tree `{tree}` has {size} bytes; limit is {limit} bytes"),
            ));
        }
        let tree_name = tree.to_owned();
        let tree = self
            .repo
            .find_tree(tree_id)
            .map_err(|source| BackendError::InvalidObject {
                oid: tree_name.clone(),
                message: format!("could not read tree `{tree_name}`: {source}"),
            })?;
        let decoded = tree
            .decode()
            .map_err(|source| BackendError::InvalidObject {
                oid: tree_name.clone(),
                message: format!("could not decode tree `{tree_name}`: {source}"),
            })?;
        let mut entries = Vec::new();
        entries
            .try_reserve(decoded.entries.len())
            .map_err(|error| {
                BackendError::new(
                    "repo.resources",
                    format!("could not reserve tree `{tree_name}` entries: {error}"),
                )
            })?;
        for entry in decoded.entries {
            let name =
                std::str::from_utf8(entry.filename).map_err(|source| BackendError::Repository {
                    code: "repo.non_utf8_path".to_owned(),
                    message: format!("tree `{tree_name}` contains a non-UTF-8 path: {source}"),
                })?;
            let mut owned_name = String::new();
            owned_name.try_reserve(name.len()).map_err(|error| {
                BackendError::new(
                    "repo.resources",
                    format!("could not reserve tree `{tree_name}` path: {error}"),
                )
            })?;
            owned_name.push_str(name);
            let oid = entry.oid.to_string();
            entries.push((
                owned_name,
                TreeEntry {
                    oid,
                    mode: u32::from(entry.mode.value()),
                },
            ));
        }
        Ok(entries)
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

    fn tree_id(&self, tree: &str) -> Result<gix::ObjectId, BackendError> {
        let oid = Self::object_id(tree)?;
        let object = self
            .repo
            .find_object(oid)
            .map_err(|source| BackendError::InvalidObject {
                oid: tree.to_owned(),
                message: format!("tree `{tree}` could not be read: {source}"),
            })?;
        if object.kind != gix::objs::Kind::Tree {
            return Err(BackendError::InvalidObject {
                oid: tree.to_owned(),
                message: format!("object `{tree}` is {}, expected tree", object.kind),
            });
        }
        Ok(oid)
    }

    fn actor(signature: &Signature) -> Result<gix::actor::Signature, BackendError> {
        if signature.name.contains(['<', '>', '\n', '\r'])
            || signature.email.contains(['<', '>', '\n', '\r'])
        {
            return Err(BackendError::InvalidInput {
                message: "signature name and email may not contain angle brackets or newlines"
                    .to_owned(),
            });
        }
        Ok(gix::actor::Signature {
            name: signature.name.clone().into(),
            email: signature.email.clone().into(),
            time: gix::date::Time {
                seconds: signature.seconds,
                offset: signature.offset,
            },
        })
    }

    fn signature_from_actor(
        signature: gix::actor::SignatureRef<'_>,
    ) -> Result<Signature, BackendError> {
        let owned = signature
            .to_owned()
            .map_err(|source| BackendError::Repository {
                code: "repo.identity".to_owned(),
                message: format!("could not parse configured identity: {source}"),
            })?;
        let name = std::str::from_utf8(owned.name.as_ref()).map_err(|source| {
            BackendError::Repository {
                code: "repo.identity".to_owned(),
                message: format!("configured identity name is not UTF-8: {source}"),
            }
        })?;
        let email = std::str::from_utf8(owned.email.as_ref()).map_err(|source| {
            BackendError::Repository {
                code: "repo.identity".to_owned(),
                message: format!("configured identity email is not UTF-8: {source}"),
            }
        })?;
        Ok(Signature {
            name: name.to_owned(),
            email: email.to_owned(),
            seconds: owned.time.seconds,
            offset: owned.time.offset,
        })
    }

    fn commit_object(&self, spec: &CommitSpec) -> Result<gix::objs::Commit, BackendError> {
        ensure_commit_input(spec)?;
        let tree = self.tree_id(&spec.tree)?;
        let parents = spec
            .parents
            .iter()
            .map(|parent| Self::object_id(parent))
            .collect::<Result<Vec<_>, _>>()?;
        let author = Self::actor(&spec.author)?;
        let committer = Self::actor(&spec.committer)?;
        let extra_headers = spec
            .extra_headers
            .iter()
            .filter(|(name, _)| name != "gpgsig" && name != "gpgsig-sha256")
            .map(|(name, value)| (name.clone().into(), value.clone().into()))
            .collect();
        Ok(gix::objs::Commit {
            tree,
            parents: parents.into(),
            author,
            committer,
            encoding: None,
            message: spec.message.as_bytes().into(),
            extra_headers,
        })
    }

    /// Write a completed commit object, signature header included, only when
    /// it stays within the size its later reads accept.
    fn write_unsigned_commit(&self, commit: gix::objs::Commit) -> Result<String, BackendError> {
        ensure_commit_bytes(&commit, "commit object")?;
        self.repo
            .write_object(commit)
            .map(|id| id.detach().to_string())
            .map_err(|source| BackendError::Repository {
                code: "repo.write".to_owned(),
                message: format!("could not write commit object: {source}"),
            })
    }

    fn commit_git_binary(&self, spec: &CommitSpec) -> Result<String, BackendError> {
        self.reject_memory("GitBinary signing")?;
        if spec
            .extra_headers
            .iter()
            .any(|(name, _)| name != "gpgsig" && name != "gpgsig-sha256")
        {
            return Err(BackendError::Unsupported {
                operation: "GitBinary signing".to_owned(),
                message: "Git commit-tree cannot preserve arbitrary extra headers".to_owned(),
            });
        }
        let tree = Self::object_id(&spec.tree)?;
        let mut command = self.git_command();
        command
            .arg("commit-tree")
            .arg(tree.to_string())
            .arg("-S")
            .arg("-F")
            .arg("-")
            .env("GIT_AUTHOR_NAME", &spec.author.name)
            .env("GIT_AUTHOR_EMAIL", &spec.author.email)
            .env("GIT_AUTHOR_DATE", raw_date(&spec.author))
            .env("GIT_COMMITTER_NAME", &spec.committer.name)
            .env("GIT_COMMITTER_EMAIL", &spec.committer.email)
            .env("GIT_COMMITTER_DATE", raw_date(&spec.committer));
        for parent in &spec.parents {
            command.arg("-p").arg(Self::object_id(parent)?.to_string());
        }
        let display = format!("{command:?}");
        let output = crate::git_command::output_with_input(command, spec.message.as_bytes())
            .map_err(|source| BackendError::Process {
                message: format!("could not run {display}: {source}"),
            })?;
        if output.exceeded {
            return Err(BackendError::new(
                "repo.resources",
                format!(
                    "Git output exceeds the {MAX_GIT_STDOUT_BYTES} byte stdout or {MAX_GIT_STDERR_BYTES} byte stderr limit"
                ),
            ));
        }
        if !output.status.success() {
            return Err(BackendError::Process {
                message: format!(
                    "{display} failed with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                ),
            });
        }
        let oid = String::from_utf8(output.stdout)
            .map_err(|source| BackendError::Process {
                message: format!("{display} returned non-UTF-8 object id: {source}"),
            })?
            .lines()
            .find(|line| !line.is_empty())
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .ok_or_else(|| BackendError::Process {
                message: format!("{display} returned no object id"),
            })?
            .to_owned();
        let _ = Self::object_id(&oid)?;
        // Git has already written the object. The bounded read rejects one
        // whose signature pushed it past `MAX_COMMIT_BYTES` before its OID is
        // returned, so no ref can name it; the unreachable object remains
        // until garbage collection.
        let actual = self.read_commit(&oid)?;
        ensure_commit_identity(spec, &actual)?;
        Ok(oid)
    }

    fn lookup_entry(tree: &gix::Tree<'_>, path: &str) -> Result<Option<EntryInfo>, BackendError> {
        let entry = tree
            .lookup_entry_by_path(Path::new(path))
            .map_err(|source| BackendError::Repository {
                code: "repo.tree".to_owned(),
                message: format!("could not look up `{path}`: {source}"),
            })?;
        Ok(entry.map(|entry| EntryInfo {
            oid: entry.object_id(),
            mode: entry.mode(),
        }))
    }

    fn collect_leaves(
        &self,
        tree_id: gix::ObjectId,
        prefix: &str,
        output: &mut Vec<String>,
    ) -> Result<(), BackendError> {
        self.collect_leaves_bounded(tree_id, prefix, output, TREE_DIFF_BOUNDS)
    }

    /// Append the leaf paths below `tree_id` to `output`, depth first.
    ///
    /// `bounds` limits one tree object, all tree objects read, the entries
    /// visited and the path text built. Every leaf and pending subtree is a
    /// visited entry whose path counts as path text, so the output and the
    /// traversal stack are bounded too; both grow by fallible reservation.
    fn collect_leaves_bounded(
        &self,
        tree_id: gix::ObjectId,
        prefix: &str,
        output: &mut Vec<String>,
        bounds: TreeDiffBounds,
    ) -> Result<(), BackendError> {
        let exceeded = |what: String| resource_error(format!("leaves below `{prefix}` {what}"));
        let reserve_error =
            |error: std::collections::TryReserveError| exceeded(format!("cannot be held: {error}"));
        let mut tree_bytes = 0_u64;
        let mut visits = 0_usize;
        let mut path_bytes = prefix.len();
        if path_bytes > bounds.path_bytes {
            return Err(exceeded(format!(
                "exceed {} bytes of path text",
                bounds.path_bytes
            )));
        }
        let mut root = String::new();
        root.try_reserve_exact(prefix.len())
            .map_err(reserve_error)?;
        root.push_str(prefix);
        let mut pending = Vec::new();
        pending.try_reserve(1).map_err(reserve_error)?;
        pending.push((tree_id, root));
        while let Some((current_id, current_prefix)) = pending.pop() {
            let header =
                self.repo
                    .find_header(current_id)
                    .map_err(|source| BackendError::Repository {
                        code: "repo.tree".to_owned(),
                        message: format!("could not read tree header `{current_id}`: {source}"),
                    })?;
            if header.kind() != gix::objs::Kind::Tree {
                return Err(BackendError::Repository {
                    code: "repo.tree".to_owned(),
                    message: format!("object `{current_id}` is {}, expected tree", header.kind()),
                });
            }
            if header.size() > bounds.object_bytes {
                return Err(exceeded(format!(
                    "include tree `{current_id}` with {} bytes; limit is {} bytes",
                    header.size(),
                    bounds.object_bytes
                )));
            }
            tree_bytes = tree_bytes
                .checked_add(header.size())
                .filter(|bytes| *bytes <= bounds.total_bytes)
                .ok_or_else(|| {
                    exceeded(format!(
                        "exceed {} bytes of tree objects",
                        bounds.total_bytes
                    ))
                })?;
            let tree =
                self.repo
                    .find_tree(current_id)
                    .map_err(|source| BackendError::Repository {
                        code: "repo.tree".to_owned(),
                        message: format!("could not read tree `{current_id}`: {source}"),
                    })?;
            let decoded = tree.decode().map_err(|source| BackendError::Repository {
                code: "repo.tree".to_owned(),
                message: format!("could not decode tree `{current_id}`: {source}"),
            })?;
            for entry in decoded.entries.into_iter().rev() {
                visits = visits
                    .checked_add(1)
                    .filter(|visits| *visits <= bounds.visits)
                    .ok_or_else(|| exceeded(format!("exceed {} tree entries", bounds.visits)))?;
                let name = std::str::from_utf8(entry.filename).map_err(|source| {
                    BackendError::Repository {
                        code: "repo.non_utf8_path".to_owned(),
                        message: format!("tree `{current_id}` contains a non-UTF-8 path: {source}"),
                    }
                })?;
                let path_text =
                    || exceeded(format!("exceed {} bytes of path text", bounds.path_bytes));
                let length = current_prefix
                    .len()
                    .checked_add(usize::from(!current_prefix.is_empty()))
                    .and_then(|length| length.checked_add(name.len()))
                    .ok_or_else(path_text)?;
                path_bytes = path_bytes
                    .checked_add(length)
                    .filter(|bytes| *bytes <= bounds.path_bytes)
                    .ok_or_else(path_text)?;
                let mut path = String::new();
                path.try_reserve_exact(length).map_err(reserve_error)?;
                if !current_prefix.is_empty() {
                    path.push_str(&current_prefix);
                    path.push('/');
                }
                path.push_str(name);
                if entry.mode.is_tree() {
                    pending.try_reserve(1).map_err(reserve_error)?;
                    pending.push((entry.oid.into(), path));
                } else {
                    output.try_reserve(1).map_err(reserve_error)?;
                    output.push(path);
                }
            }
        }
        Ok(())
    }

    fn normalized_paths(paths: &[String]) -> Result<BTreeSet<String>, BackendError> {
        let mut normalized = BTreeSet::new();
        for path in paths {
            Self::validate_path(path)?;
            normalized.insert(path.clone());
        }
        Ok(normalized)
    }

    fn normalized_paths_strict(paths: &[String]) -> Result<BTreeSet<String>, BackendError> {
        let mut normalized = BTreeSet::new();
        for path in paths {
            Self::validate_path(path)?;
            if !normalized.insert(path.clone()) {
                return Err(Self::path_conflict(
                    path,
                    format!("duplicate repository path `{path}`"),
                ));
            }
        }
        Ok(normalized)
    }

    fn validate_path(path: &str) -> Result<(), BackendError> {
        if path.is_empty() || path.starts_with('/') || path.ends_with('/') || path.contains("//") {
            return Err(Self::path_conflict(
                path,
                format!("invalid repository path `{path}`"),
            ));
        }
        if path
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
        {
            return Err(Self::path_conflict(
                path,
                format!("invalid repository path `{path}`"),
            ));
        }
        Ok(())
    }

    fn path_conflict(path: &str, message: impl Into<String>) -> BackendError {
        BackendError::PathConflict {
            path: path.to_owned(),
            message: message.into(),
        }
    }

    fn ancestors(path: &str) -> impl Iterator<Item = &str> {
        path.match_indices('/').map(|(index, _)| &path[..index])
    }

    /// Whether one path equals or contains the other; the scan-free
    /// [`Self::overlaps_any`] is checked against this definition.
    #[cfg(test)]
    fn paths_overlap(left: &str, right: &str) -> bool {
        left == right
            || left
                .strip_prefix(right)
                .is_some_and(|suffix| suffix.starts_with('/'))
            || right
                .strip_prefix(left)
                .is_some_and(|suffix| suffix.starts_with('/'))
    }

    /// Whether `path` equals, lies inside or contains any member of `paths`,
    /// without a scan: each ancestor of `path` is looked up directly, and
    /// every descendant sorts in the contiguous range that starts at `path/`.
    fn overlaps_any(paths: &BTreeSet<String>, path: &str) -> bool {
        if paths.contains(path) {
            return true;
        }
        if path
            .match_indices('/')
            .filter_map(|(index, _)| path.get(..index))
            .any(|ancestor| paths.contains(ancestor))
        {
            return true;
        }
        let children = format!("{path}/");
        paths
            .range::<str, _>((Bound::Included(children.as_str()), Bound::Unbounded))
            .next()
            .is_some_and(|next| next.starts_with(&children))
    }

    fn hunk_kind(path: &str, mode: u32) -> Result<gix::objs::tree::EntryKind, BackendError> {
        match mode {
            0o100_644 => Ok(gix::objs::tree::EntryKind::Blob),
            0o100_755 => Ok(gix::objs::tree::EntryKind::BlobExecutable),
            _ => Err(Self::path_conflict(
                path,
                format!("hunk path `{path}` has unsupported regular-file mode {mode:o}"),
            )),
        }
    }

    fn validate_hunk_edits(
        base: &gix::Tree<'_>,
        target: &gix::Tree<'_>,
        full_paths: &BTreeSet<String>,
        hunks: &[HunkEdit],
    ) -> Result<Vec<usize>, BackendError> {
        let mut hunk_paths = BTreeSet::<String>::new();
        for hunk in hunks {
            Self::validate_path(&hunk.path)?;
            if Self::overlaps_any(&hunk_paths, &hunk.path) {
                return Err(Self::path_conflict(
                    &hunk.path,
                    format!("hunk path `{}` overlaps another hunk edit", hunk.path),
                ));
            }
            hunk_paths.insert(hunk.path.clone());
            let _ = Self::hunk_kind(&hunk.path, hunk.mode)?;
            if Self::overlaps_any(full_paths, &hunk.path) {
                return Err(Self::path_conflict(
                    &hunk.path,
                    format!("hunk path `{}` overlaps a whole-path edit", hunk.path),
                ));
            }
            let base_entry = Self::lookup_entry(base, &hunk.path)?;
            let target_entry = Self::lookup_entry(target, &hunk.path)?;
            if base_entry.is_none() && target_entry.is_none() {
                return Err(Self::path_conflict(
                    &hunk.path,
                    format!("hunk path `{}` is absent from both trees", hunk.path),
                ));
            }
            if base_entry.is_some_and(|entry| entry.mode.is_tree())
                || target_entry.is_some_and(|entry| entry.mode.is_tree())
            {
                return Err(Self::path_conflict(
                    &hunk.path,
                    format!("hunk path `{}` would replace a directory", hunk.path),
                ));
            }
            for ancestor in Self::ancestors(&hunk.path) {
                if Self::lookup_entry(base, ancestor)?.is_some_and(|entry| !entry.mode.is_tree())
                    || Self::lookup_entry(target, ancestor)?
                        .is_some_and(|entry| !entry.mode.is_tree())
                {
                    return Err(Self::path_conflict(
                        &hunk.path,
                        format!("hunk path `{}` crosses a blob ancestor", hunk.path),
                    ));
                }
            }
            if hunk.bytes.is_some()
                && (base_entry.is_some_and(|entry| !entry.mode.is_blob())
                    || target_entry.is_some_and(|entry| !entry.mode.is_blob()))
            {
                return Err(Self::path_conflict(
                    &hunk.path,
                    format!("hunk path `{}` is not a regular file", hunk.path),
                ));
            }
        }
        let mut order = (0..hunks.len()).collect::<Vec<_>>();
        order.sort_unstable_by(|left, right| hunks[*left].path.cmp(&hunks[*right].path));
        Ok(order)
    }

    fn validate_tree_changes(
        &self,
        base: &gix::Tree<'_>,
        target: &gix::Tree<'_>,
        paths: &BTreeSet<String>,
    ) -> Result<Vec<TreeChange>, BackendError> {
        let mut changes = Vec::new();
        for path in paths {
            let base_entry = Self::lookup_entry(base, path)?;
            let target_entry = Self::lookup_entry(target, path)?;
            for ancestor in Self::ancestors(path) {
                if let Some(entry) = Self::lookup_entry(target, ancestor)?
                    && !entry.mode.is_tree()
                    && !(target_entry.is_none() && paths.contains(ancestor))
                {
                    return Err(Self::path_conflict(
                        path,
                        format!("target file `{ancestor}` would be clobbered by child `{path}`"),
                    ));
                }
                if let Some(entry) = Self::lookup_entry(base, ancestor)?
                    && !entry.mode.is_tree()
                    && !paths.contains(ancestor)
                {
                    return Err(Self::path_conflict(
                        path,
                        format!("base file `{ancestor}` would be clobbered by child `{path}`"),
                    ));
                }
            }
            let target_leaf = target_entry.filter(|entry| !entry.mode.is_tree());
            if target_entry.is_some_and(|entry| entry.mode.is_tree())
                && base_entry.is_some_and(|entry| entry.mode.is_tree())
            {
                return Err(Self::path_conflict(
                    path,
                    format!("`{path}` names a directory in both trees"),
                ));
            }
            if let Some(base_entry) = base_entry
                .filter(|entry| entry.mode.is_tree())
                .filter(|_| target_leaf.is_some() || target_entry.is_none())
            {
                let mut leaves = Vec::new();
                self.collect_leaves(base_entry.oid, path, &mut leaves)?;
                if let Some(unassigned) = leaves.iter().find(|leaf| !paths.contains(*leaf)) {
                    return Err(Self::path_conflict(
                        path,
                        format!("replacing `{path}` would lose unassigned leaf `{unassigned}`"),
                    ));
                }
            }
            if let Some(target_entry) = target_entry
                .filter(|entry| entry.mode.is_tree())
                .filter(|_| base_entry.is_some_and(|entry| !entry.mode.is_tree()))
            {
                let mut leaves = Vec::new();
                self.collect_leaves(target_entry.oid, path, &mut leaves)?;
                if let Some(unassigned) = leaves.iter().find(|leaf| !paths.contains(*leaf)) {
                    return Err(Self::path_conflict(
                        path,
                        format!(
                            "replacing `{path}` would omit unassigned target leaf `{unassigned}`"
                        ),
                    ));
                }
            }
            changes.push((path.clone(), base_entry, target_leaf));
        }
        Ok(changes)
    }

    fn ref_name(name: &str) -> Result<gix::refs::FullName, BackendError> {
        name.to_owned()
            .try_into()
            .map_err(|source| BackendError::RefEdit {
                name: name.to_owned(),
                message: format!("invalid reference name `{name}`: {source}"),
            })
    }

    fn ref_target(&self, name: &str) -> Result<Option<String>, BackendError> {
        let Some(mut reference) =
            self.repo
                .try_find_reference(name)
                .map_err(|source| BackendError::Repository {
                    code: "repo.refs".to_owned(),
                    message: format!("could not read reference `{name}`: {source}"),
                })?
        else {
            return Ok(None);
        };
        reference
            .peel_to_id()
            .map(|id| Some(id.to_string()))
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not peel reference `{name}`: {source}"),
            })
    }

    /// List direct references under `prefix`, failing once more than `limit`
    /// references, direct or symbolic, have been read.
    fn refs_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<RefValue>, BackendError> {
        let references = self
            .repo
            .references()
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not initialize reference iteration: {source}"),
            })?;
        let iter = references
            .prefixed(prefix)
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not select reference prefix `{prefix}`: {source}"),
            })?;
        let mut values = Vec::new();
        let mut seen = 0usize;
        for reference in iter {
            let reference = reference.map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not read a reference under `{prefix}`: {source}"),
            })?;
            seen = seen.saturating_add(1);
            if seen > limit {
                return Err(ref_limit_error(prefix, limit));
            }
            let gix::refs::TargetRef::Object(oid) = reference.target() else {
                continue;
            };
            values.try_reserve(1).map_err(|error| {
                BackendError::new(
                    "repo.resources",
                    format!("could not allocate references under `{prefix}`: {error}"),
                )
            })?;
            values.push(RefValue {
                name: reference.name().to_string(),
                oid: oid.to_string(),
            });
        }
        values.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        Ok(values)
    }

    fn reachable(&self, start: gix::ObjectId, target: gix::ObjectId) -> Result<bool, BackendError> {
        let walk =
            self.repo
                .rev_walk([start])
                .all()
                .map_err(|source| BackendError::Repository {
                    code: "repo.rev_walk".to_owned(),
                    message: format!("could not walk history from `{start}`: {source}"),
                })?;
        for item in walk {
            let info = item.map_err(|source| BackendError::Repository {
                code: "repo.rev_walk".to_owned(),
                message: format!("could not walk history from `{start}`: {source}"),
            })?;
            if info.id == target {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl VcsBackend for Writer {
    fn inspect(&self, target: &str, base: &str) -> Result<Snapshot, BackendError> {
        self.inspector
            .inspect(target, base)
            .map_err(BackendError::Inspect)
    }

    fn state(&self) -> Result<RepoState, BackendError> {
        let head = self
            .repo
            .head()
            .map_err(|source| BackendError::Repository {
                code: "repo.head".to_owned(),
                message: format!("could not read HEAD: {source}"),
            })?;
        let branch = head
            .referent_name()
            .map(|name| std::str::from_utf8(name.as_bstr()))
            .transpose()
            .map_err(|source| BackendError::Repository {
                code: "repo.head".to_owned(),
                message: format!("branch name is not UTF-8: {source}"),
            })?
            .map(ToOwned::to_owned);
        let head = head.id().map(|id| id.to_string());
        let status = self
            .repo
            .status(gix::progress::Discard)
            .map_err(|source| BackendError::Repository {
                code: "repo.status".to_owned(),
                message: format!("could not initialize repository status: {source}"),
            })?
            .untracked_files(gix::status::UntrackedFiles::Files);
        let changes = status
            .into_iter(Vec::<gix::bstr::BString>::new())
            .map_err(|source| BackendError::Repository {
                code: "repo.status".to_owned(),
                message: format!("could not inspect repository status: {source}"),
            })?;
        let mut dirty = false;
        for item in changes {
            item.map_err(|source| BackendError::Repository {
                code: "repo.status".to_owned(),
                message: format!("could not inspect repository status: {source}"),
            })?;
            dirty = true;
        }
        Ok(RepoState {
            head,
            branch,
            dirty,
        })
    }

    fn read_commit(&self, revision: &str) -> Result<CommitRecord, BackendError> {
        let id = self.resolve_commit_id(revision)?;
        let commit = self
            .repo
            .find_commit(id)
            .map_err(|source| BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not read commit `{revision}`: {source}"),
            })?;
        let decoded = commit
            .decode()
            .map_err(|source| BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not decode commit `{revision}`: {source}"),
            })?;
        let author = Self::signature_from_actor(decoded.author().map_err(|source| {
            BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not decode author in `{revision}`: {source}"),
            }
        })?)?;
        let committer = Self::signature_from_actor(decoded.committer().map_err(|source| {
            BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not decode committer in `{revision}`: {source}"),
            }
        })?)?;
        let message = String::from_utf8(decoded.message.to_vec()).map_err(|source| {
            BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("commit message `{revision}` is not UTF-8: {source}"),
            }
        })?;
        let mut extra_headers = Vec::new();
        if let Some(encoding) = &decoded.encoding {
            extra_headers.push(("encoding".to_owned(), encoding.to_vec()));
        }
        for (name, value) in &decoded.extra_headers {
            let name =
                String::from_utf8(name.to_vec()).map_err(|source| BackendError::InvalidObject {
                    oid: revision.to_owned(),
                    message: format!("commit header name in `{revision}` is not UTF-8: {source}"),
                })?;
            extra_headers.push((name, value.as_ref().to_vec()));
        }
        Ok(CommitRecord {
            oid: id.to_string(),
            tree: decoded.tree().to_string(),
            parents: decoded.parents().map(|parent| parent.to_string()).collect(),
            author,
            committer,
            message,
            extra_headers,
        })
    }

    fn tree_of(&self, revision: &str) -> Result<String, BackendError> {
        let id = self.resolve_commit_id(revision)?;
        let commit = self
            .repo
            .find_commit(id)
            .map_err(|source| BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not read commit `{revision}`: {source}"),
            })?;
        commit
            .tree_id()
            .map(|tree| tree.to_string())
            .map_err(|source| BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not read tree for `{revision}`: {source}"),
            })
    }

    fn build_tree(
        &mut self,
        base_tree: &str,
        target_tree: &str,
        paths: &[String],
    ) -> Result<String, BackendError> {
        let base_id = self.tree_id(base_tree)?;
        let target_id = self.tree_id(target_tree)?;
        let base = self
            .repo
            .find_tree(base_id)
            .map_err(|source| BackendError::Repository {
                code: "repo.tree".to_owned(),
                message: format!("could not read base tree `{base_tree}`: {source}"),
            })?;
        let target = self
            .repo
            .find_tree(target_id)
            .map_err(|source| BackendError::Repository {
                code: "repo.tree".to_owned(),
                message: format!("could not read target tree `{target_tree}`: {source}"),
            })?;
        let paths = Self::normalized_paths(paths)?;
        let changes = self.validate_tree_changes(&base, &target, &paths)?;

        let mut editor =
            self.repo
                .edit_tree(base_id)
                .map_err(|source| BackendError::Repository {
                    code: "repo.tree".to_owned(),
                    message: format!("could not edit base tree `{base_tree}`: {source}"),
                })?;
        let mut deletions = changes
            .iter()
            .filter(|(_, _, target)| target.is_none())
            .collect::<Vec<_>>();
        deletions.sort_unstable_by(|left, right| {
            path_depth(&right.0)
                .cmp(&path_depth(&left.0))
                .then_with(|| left.0.cmp(&right.0))
        });
        for (path, _, _) in deletions {
            editor
                .remove_leaf(path)
                .map_err(|source| Self::path_conflict(path, source.to_string()))?;
        }
        let mut additions = changes
            .iter()
            .filter(|(_, _, target)| target.is_some())
            .collect::<Vec<_>>();
        additions.sort_unstable_by(|left, right| {
            path_depth(&left.0)
                .cmp(&path_depth(&right.0))
                .then_with(|| left.0.cmp(&right.0))
        });
        for (path, _, target_entry) in additions {
            if let Some(target_entry) = target_entry {
                editor
                    .upsert(path, target_entry.mode.kind(), target_entry.oid)
                    .map_err(|source| Self::path_conflict(path, source.to_string()))?;
            }
        }
        editor
            .write()
            .map(|id| id.detach().to_string())
            .map_err(|source| BackendError::Repository {
                code: "repo.write".to_owned(),
                message: format!("could not write replay tree: {source}"),
            })
    }

    fn build_tree_with_hunks(
        &mut self,
        base_tree: &str,
        target_tree: &str,
        paths: &[String],
        hunks: &[HunkEdit],
    ) -> Result<String, BackendError> {
        if hunks.is_empty() {
            return self.build_tree(base_tree, target_tree, paths);
        }

        let full_paths = Self::normalized_paths_strict(paths)?;
        let order = {
            let base_id = self.tree_id(base_tree)?;
            let target_id = self.tree_id(target_tree)?;
            let base = self
                .repo
                .find_tree(base_id)
                .map_err(|source| BackendError::Repository {
                    code: "repo.tree".to_owned(),
                    message: format!("could not read base tree `{base_tree}`: {source}"),
                })?;
            let target =
                self.repo
                    .find_tree(target_id)
                    .map_err(|source| BackendError::Repository {
                        code: "repo.tree".to_owned(),
                        message: format!("could not read target tree `{target_tree}`: {source}"),
                    })?;
            Self::validate_hunk_edits(&base, &target, &full_paths, hunks)?
        };

        // Build all whole-path edits first. The second editor only changes
        // explicit hunk blobs and therefore never reads or applies text.
        let whole_tree = self.build_tree(base_tree, target_tree, paths)?;
        let whole_tree_id = self.tree_id(&whole_tree)?;
        let mut editor =
            self.repo
                .edit_tree(whole_tree_id)
                .map_err(|source| BackendError::Repository {
                    code: "repo.tree".to_owned(),
                    message: format!("could not edit hunk tree `{whole_tree}`: {source}"),
                })?;
        for index in order {
            let hunk = &hunks[index];
            let kind = Self::hunk_kind(&hunk.path, hunk.mode)?;
            match &hunk.bytes {
                Some(bytes) => {
                    let blob = self
                        .repo
                        .write_blob(bytes)
                        .map_err(|source| BackendError::Repository {
                            code: "repo.write".to_owned(),
                            message: format!(
                                "could not write hunk blob for `{}`: {source}",
                                hunk.path
                            ),
                        })?
                        .detach();
                    editor
                        .upsert(&hunk.path, kind, blob)
                        .map_err(|source| Self::path_conflict(&hunk.path, source.to_string()))?;
                }
                None => {
                    editor
                        .remove_leaf(&hunk.path)
                        .map_err(|source| Self::path_conflict(&hunk.path, source.to_string()))?;
                }
            }
        }
        editor
            .write()
            .map(|id| id.detach().to_string())
            .map_err(|source| BackendError::Repository {
                code: "repo.write".to_owned(),
                message: format!("could not write hunk replay tree: {source}"),
            })
    }

    fn commit(&mut self, spec: &CommitSpec) -> Result<String, BackendError> {
        let commit = self.commit_object(spec)?;
        match spec.sign {
            SignMode::Off => self.write_unsigned_commit(commit),
            SignMode::Native => {
                self.reject_memory("native signing")?;
                // A signature only adds bytes: bound the payload before the
                // signer serializes and receives it.
                ensure_commit_bytes(&commit, "commit payload to sign")?;
                let options = self.repo.commit_signing_options().map_err(|source| {
                    BackendError::Repository {
                        code: "repo.signing".to_owned(),
                        message: format!(
                            "could not resolve native signing configuration: {source}"
                        ),
                    }
                })?;
                let signed = commit
                    .sign(options)
                    .map_err(|source| BackendError::Repository {
                        code: "repo.signing".to_owned(),
                        message: format!("could not sign commit natively: {source}"),
                    })?;
                // The signature header counts against the same limit.
                self.write_unsigned_commit(signed)
            }
            SignMode::GitBinary => {
                ensure_commit_bytes(&commit, "commit payload to sign")?;
                self.commit_git_binary(spec)
            }
        }
    }

    fn store_plan(
        &mut self,
        parent: &str,
        text: &str,
        committer: &Signature,
    ) -> Result<String, BackendError> {
        let blob = self
            .repo
            .write_blob(text.as_bytes())
            .map_err(|source| BackendError::Repository {
                code: "repo.write".to_owned(),
                message: format!("could not write plan blob: {source}"),
            })?
            .detach();
        let tree = gix::objs::Tree {
            entries: vec![gix::objs::tree::Entry {
                mode: gix::objs::tree::EntryKind::Blob.into(),
                filename: "plan.toml".into(),
                oid: blob,
            }],
        };
        let tree = self
            .repo
            .write_object(tree)
            .map_err(|source| BackendError::Repository {
                code: "repo.write".to_owned(),
                message: format!("could not write plan tree: {source}"),
            })?
            .detach();
        let spec = CommitSpec {
            tree: tree.to_string(),
            parents: vec![self.resolve_commit_id(parent)?.to_string()],
            author: committer.clone(),
            committer: committer.clone(),
            message: text.to_owned(),
            extra_headers: Vec::new(),
            sign: SignMode::Off,
        };
        self.commit(&spec)
    }

    fn runner(&self) -> Result<Signature, BackendError> {
        let configured = self
            .repo
            .committer()
            .ok_or_else(|| BackendError::Repository {
                code: "repo.identity".to_owned(),
                message: "repository committer identity is not configured".to_owned(),
            })?;
        let configured = configured.map_err(|source| BackendError::Repository {
            code: "repo.identity".to_owned(),
            message: format!("could not read repository committer identity: {source}"),
        })?;
        Self::signature_from_actor(configured)
    }

    fn signing_default(&self) -> Result<bool, BackendError> {
        self.repo
            .config_snapshot()
            .try_boolean("commit.gpgSign")
            .map(|value| value.unwrap_or(false))
            .map_err(|source| BackendError::Repository {
                code: "repo.signing".to_owned(),
                message: format!("could not resolve default signing configuration: {source}"),
            })
    }

    fn signature_state(&self, oid: &str) -> Result<char, BackendError> {
        let object = Self::object_id(oid)?;
        let mut command = self.git_command();
        // Audit this object's bytes, not a refs/replace substitute. Display
        // diagnostics can start with "Good" even when the actual status is U.
        command.args([
            "--no-replace-objects",
            "show",
            "--no-show-signature",
            "--no-notes",
            "--no-color",
            "-s",
            "--format=%G?",
            &object.to_string(),
            "--",
        ]);
        let display = format!("{command:?}");
        let output =
            crate::git_command::output(command).map_err(|source| BackendError::Process {
                message: format!("could not run {display}: {source}"),
            })?;
        if output.exceeded {
            return Err(BackendError::new(
                "repo.resources",
                format!(
                    "Git output exceeds the {MAX_GIT_STDOUT_BYTES} byte stdout or {MAX_GIT_STDERR_BYTES} byte stderr limit"
                ),
            ));
        }
        if !output.status.success() {
            return Err(BackendError::Process {
                message: format!(
                    "{display} failed with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                ),
            });
        }
        parse_signature_status(&output.stdout).ok_or_else(|| BackendError::Process {
            message: format!(
                "{display} returned malformed signature status: {:?}",
                String::from_utf8_lossy(&output.stdout)
            ),
        })
    }

    fn ref_value(&self, name: &str) -> Result<Option<String>, BackendError> {
        self.ref_target(name)
    }

    fn refs(&self, prefix: &str) -> Result<Vec<RefValue>, BackendError> {
        self.refs_with_prefix(prefix, usize::MAX)
    }

    fn refs_bounded(&self, prefix: &str, limit: usize) -> Result<Vec<RefValue>, BackendError> {
        self.refs_with_prefix(prefix, limit)
    }

    fn edit_refs(&mut self, edits: &[RefEdit], committer: &Signature) -> Result<(), BackendError> {
        self.reject_memory("reference edits")?;
        let mut prepared = Vec::new();
        for edit in edits {
            let name = Self::ref_name(&edit.name)?;
            let expected = match &edit.expected {
                Some(oid) => gix::refs::transaction::PreviousValue::MustExistAndMatch(
                    gix::refs::Target::Object(Self::object_id(oid)?),
                ),
                None => gix::refs::transaction::PreviousValue::MustNotExist,
            };
            let change = match &edit.new {
                Some(oid) => gix::refs::transaction::Change::Update {
                    log: gix::refs::transaction::LogChange {
                        mode: gix::refs::transaction::RefLog::AndReference,
                        force_create_reflog: false,
                        message: "gitmonger".into(),
                    },
                    expected,
                    new: gix::refs::Target::Object(Self::object_id(oid)?),
                },
                None if edit.expected.is_some() => gix::refs::transaction::Change::Delete {
                    expected,
                    log: gix::refs::transaction::RefLog::AndReference,
                },
                None => {
                    return Err(BackendError::RefEdit {
                        name: edit.name.clone(),
                        message: "deleting a reference requires an expected object id".to_owned(),
                    });
                }
            };
            prepared.push(gix::refs::transaction::RefEdit {
                change,
                name,
                deref: false,
            });
        }
        if prepared.is_empty() {
            return Ok(());
        }
        let actor = Self::actor(committer)?;
        let mut time_buf = gix::date::parse::TimeBuf::default();
        let actor = actor.to_ref(&mut time_buf);
        self.repo
            .refs
            .transaction()
            .prepare(
                prepared,
                gix::lock::acquire::Fail::Immediately,
                gix::lock::acquire::Fail::Immediately,
            )
            .map_err(|source| BackendError::Repository {
                code: "repo.ref_prepare".to_owned(),
                message: format!("could not prepare reference edits: {source}"),
            })?
            .commit(Some(actor))
            .map(|_| ())
            .map_err(|source| BackendError::Repository {
                code: "repo.ref_commit".to_owned(),
                message: format!("reference edits were only partially applied: {source}"),
            })
    }

    fn published(&self, target: &str, branch: &str) -> Result<Published, BackendError> {
        let target = self.resolve_commit_id(target)?;
        let remote_values = self.refs_with_prefix("refs/remotes/", usize::MAX)?;
        let mut remote_refs = Vec::new();
        for value in remote_values {
            let remote = Self::object_id(&value.oid)?;
            if self.reachable(remote, target)? {
                remote_refs.push(value.name);
            }
        }
        remote_refs.sort_unstable();
        let upstream = self
            .repo
            .try_find_reference(branch)
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not read branch `{branch}`: {source}"),
            })?
            .and_then(|reference| reference.remote_tracking_ref_name(gix::remote::Direction::Fetch))
            .transpose()
            .map_err(|source| BackendError::Repository {
                code: "repo.upstream".to_owned(),
                message: format!("could not resolve upstream for `{branch}`: {source}"),
            })?
            .map(|name| name.to_string());
        Ok(Published {
            remote_refs,
            upstream,
        })
    }

    fn read_blob(&self, oid: &str) -> Result<Vec<u8>, BackendError> {
        let oid_value = Self::object_id(oid)?;
        self.repo
            .find_blob(oid_value)
            .map(|blob| blob.data.clone())
            .map_err(|source| BackendError::InvalidObject {
                oid: oid.to_owned(),
                message: format!("could not read blob `{oid}`: {source}"),
            })
    }

    fn read_blob_bounded(&self, oid: &str, limit: usize) -> Result<Vec<u8>, BackendError> {
        Writer::read_blob_bounded(self, oid, limit)
    }

    fn read_tree(&self, tree: &str) -> Result<Vec<(String, TreeEntry)>, BackendError> {
        Writer::read_tree_bounded(self, tree, usize::MAX)
    }

    fn read_tree_bounded(
        &self,
        tree: &str,
        limit: usize,
    ) -> Result<Vec<(String, TreeEntry)>, BackendError> {
        Writer::read_tree_bounded(self, tree, limit)
    }

    fn work_dir(&self) -> Result<PathBuf, BackendError> {
        Writer::work_dir(self)
    }

    fn checkout_state(&self) -> Result<CheckoutState, BackendError> {
        Writer::checkout_state(self)
    }

    fn checkout(&mut self, commit: &str) -> Result<(), BackendError> {
        Writer::checkout(self, commit)
    }

    fn dirtied_against(&self, commit: &str) -> Result<Dirty, BackendError> {
        Writer::dirtied_against(self, commit)
    }

    fn restore_tracked(&mut self, commit: &str, paths: &[PathBuf]) -> Result<(), BackendError> {
        Writer::restore_tracked(self, commit, paths)
    }

    fn restore_checkout(&mut self, state: &CheckoutState) -> Result<(), BackendError> {
        Writer::restore_checkout(self, state)
    }

    fn gate_note(&self, tree: &str) -> Result<Option<Vec<u8>>, BackendError> {
        Writer::gate_note(self, tree)
    }

    fn write_gate_note(
        &mut self,
        tree: &str,
        note: &[u8],
        committer: &Signature,
    ) -> Result<(), BackendError> {
        Writer::write_gate_note(self, tree, note, committer)
    }

    fn acquire_operation_lock(&self) -> Result<OperationLock, BackendError> {
        Writer::acquire_operation_lock(self)
    }
}

#[derive(Clone, Copy)]
struct EntryInfo {
    oid: gix::ObjectId,
    mode: gix::objs::tree::EntryMode,
}

type TreeChange = (String, Option<EntryInfo>, Option<EntryInfo>);

fn parse_signature_status(output: &[u8]) -> Option<char> {
    match output {
        [status, b'\n'] | [status, b'\r', b'\n']
            if matches!(
                status,
                b'G' | b'B' | b'U' | b'X' | b'Y' | b'R' | b'E' | b'N'
            ) =>
        {
            Some(char::from(*status))
        }
        _ => None,
    }
}

fn path_depth(path: &str) -> usize {
    path.bytes().filter(|byte| *byte == b'/').count()
}

fn raw_date(signature: &Signature) -> String {
    let offset = signature.offset;
    let sign = if offset < 0 { '-' } else { '+' };
    let minutes = offset.unsigned_abs() / 60;
    format!(
        "@{} {sign}{:02}{:02}",
        signature.seconds,
        minutes / 60,
        minutes % 60
    )
}

fn ensure_commit_identity(spec: &CommitSpec, actual: &CommitRecord) -> Result<(), BackendError> {
    let expected_parents = spec.parents.iter().map(String::as_str).collect::<Vec<_>>();
    let actual_parents = actual
        .parents
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let expected_headers = spec
        .extra_headers
        .iter()
        .filter(|(name, _)| name != "gpgsig" && name != "gpgsig-sha256")
        .collect::<Vec<_>>();
    let actual_headers = actual
        .extra_headers
        .iter()
        .filter(|(name, _)| name != "gpgsig" && name != "gpgsig-sha256")
        .collect::<Vec<_>>();
    if actual.tree != spec.tree
        || actual_parents != expected_parents
        || actual.author != spec.author
        || actual.committer != spec.committer
        || actual.message != spec.message
        || actual_headers != expected_headers
    {
        return Err(BackendError::Process {
            message:
                "git commit-tree returned a commit whose payload differs from the requested spec"
                    .to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        CommitSpec, SignMode, Storage, TreeDiffBounds, TreeEntry, VcsBackend, Writer,
        parse_signature_status, serialized_tree_entry_bytes,
    };
    use gitmonger_fixtures::GitRepository;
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

        let result = (|| -> Result<(), Box<dyn Error>> {
            let repository = GitRepository::new()?;
            repository.write_file("file.txt", b"base\n")?;
            repository.add_all()?;
            let source = repository.commit_at("source", 1_700_000_000)?;

            let home = tempdir()?;
            let key = home.path().join("signing-key");
            let generated = match Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(&key)
                .output()
            {
                Ok(output) => output,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    eprintln!(
                        "skipped custom config signing regression: ssh-keygen is unavailable"
                    );
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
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
    fn serialized_tree_entry_size_rejects_unknown_object_id_encoding() {
        let entry = TreeEntry {
            oid: "odd".to_owned(),
            mode: 0o100_644,
        };
        let error = serialized_tree_entry_bytes("tree", "a", &entry).expect_err("invalid OID");
        assert_eq!(error.code(), "repo.invalid_object");
    }
}
