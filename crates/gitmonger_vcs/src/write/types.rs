//! Public values and errors used by repository write operations.

use thiserror::Error as ThisError;

use crate::inspect::Error as InspectError;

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
#[must_use]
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
