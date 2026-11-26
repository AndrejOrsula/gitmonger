use gitmonger_vcs::write::BackendError;
use serde::Serialize;
use thiserror::Error;

use crate::Finding;

/// Error returned by [`super::undo`], [`super::backups`] and [`super::unlock`].
#[derive(Debug, Error)]
#[error("{message}")]
pub struct AdminError {
    pub(super) code: String,
    pub(super) status: u8,
    pub(super) message: String,
    /// Findings collected before the operation failed.
    pub findings: Vec<Finding>,
    /// Administrative report when a write failed after removing some refs.
    pub partial: Option<Box<BackupsReport>>,
}

impl AdminError {
    /// Stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Command exit classification.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.status
    }

    /// Human-readable error detail.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    pub(super) fn repository(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            status: 5,
            message: message.into(),
            findings: Vec::new(),
            partial: None,
        }
    }

    pub(super) fn usage(message: impl Into<String>) -> Self {
        Self {
            code: "usage".to_owned(),
            status: 1,
            message: message.into(),
            findings: Vec::new(),
            partial: None,
        }
    }
}

impl From<BackendError> for AdminError {
    fn from(error: BackendError) -> Self {
        Self::repository(error.code().to_owned(), error.to_string())
    }
}

/// Counts for an administrative report.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct AdminSummary {
    /// Number of refs returned by the backup, run, and reparent prefixes.
    pub refs: usize,
    /// Number of refs with a canonical branch/slot shape.
    pub recognized: usize,
    /// Number of complete backup/run slot pairs.
    pub paired: usize,
    /// Number of malformed refs.
    pub malformed: usize,
    /// Number of recognized refs without a pair.
    pub orphaned: usize,
    /// Number of refs selected for a dry-run or write prune.
    pub selected: usize,
    /// Number of refs actually removed.
    pub removed: usize,
}

/// Result of the guarded undo operation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct UndoReport {
    /// Findings about unrelated malformed or orphaned administrative refs.
    pub findings: Vec<Finding>,
    /// Administrative counts.
    pub summary: AdminSummary,
    /// Full current branch ref.
    pub branch: String,
    /// Run commit before undo.
    pub from: String,
    /// Backup commit selected for restoration.
    pub to: String,
    /// Selected backup ref.
    pub backup_ref: String,
    /// Selected completed run ref.
    pub run_ref: String,
    /// Whether checkout and branch publication were performed.
    pub applied: bool,
}

/// The kind of an administrative ref.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BackupKind {
    /// A ref preserving the source commit.
    Backup,
    /// A ref naming the current result of a replay run.
    Run,
    /// A ref naming the reparent record for a replay with rewritten descendants.
    Reparent,
}

/// One recognized backup, run or reparent ref.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BackupRef {
    /// Full ref name.
    pub name: String,
    /// Referenced commit object id.
    pub oid: String,
    /// Short branch name, preserving slash components.
    pub branch: String,
    /// Canonical numeric administrative slot.
    pub slot: u64,
    /// Whether this is a backup, run or reparent ref.
    pub kind: BackupKind,
}

/// Result of listing and optionally pruning administrative refs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BackupsReport {
    /// Recognized refs, sorted by full name.
    pub refs: Vec<BackupRef>,
    /// Findings for malformed, orphaned, or unreadable refs.
    pub findings: Vec<Finding>,
    /// Administrative counts.
    pub summary: AdminSummary,
    /// Refs selected for removal.  This is populated for a prune dry run.
    pub selected: Vec<String>,
    /// Refs actually removed.
    pub removed: Vec<String>,
    /// Whether selected refs were removed.
    pub applied: bool,
}

/// Recorded owner of an operation lock, as reported by [`super::unlock`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct LockOwnerReport {
    /// Process ID of the owner.
    pub pid: u32,
    /// Process start time in clock ticks since boot, when recorded.
    pub start_ticks: Option<u64>,
    /// Kernel boot ID of the owner's host, when recorded.
    pub boot_id: Option<String>,
    /// Host name of the owner, when recorded.
    pub host: Option<String>,
}

/// Result of inspecting, and optionally removing, the operation lock.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct UnlockReport {
    /// Path of the operation lock file.
    pub path: String,
    /// Whether a lock file was present.
    pub held: bool,
    /// Recorded owner; `null` when no lock is held or the lock records none.
    pub owner: Option<LockOwnerReport>,
    /// `running`, `exited` or `unknown`; `null` when no lock is held.
    pub owner_state: Option<&'static str>,
    /// How the owner state was established, when a lock is held.
    pub reason: Option<String>,
    /// Whether `--apply` may remove the lock: only a provably exited owner's.
    pub removable: bool,
    /// Whether the lock file was removed.
    pub applied: bool,
}
