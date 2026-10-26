#![forbid(unsafe_code)]
//! Core plan, replay, and verification primitives.

pub mod admin;
pub mod apply;
pub mod check;
pub mod explain;
pub mod gate;
pub mod hunks;
pub mod metadata;
pub mod model;
pub mod order;
pub use gitmonger_vcs::process;
pub mod range;
mod resource;
pub use resource::limits;
mod commit_headers;
pub mod signature;
pub mod structural;
pub mod verify;

pub use admin::{
    AdminError, AdminSummary, BackupKind, BackupRef, BackupsReport, LockOwnerReport, UndoReport,
    UnlockReport, backups, undo, unlock,
};
pub use apply::{
    AppliedCommit, AppliedDescendant, ApplyError, ApplyOptions, ApplyReport, ApplyTrailer, apply,
};
pub use explain::{ExplainError, ExplainPath, ExplainReport, ExplainUnit, explain};
pub use gate::session::{GateReport, GateRun};
pub use gate::{CacheMode, GateOptions, GateStage};
pub use verify::{VerifiedCommit, VerifyError, VerifyOptions, VerifyReport, verify};

pub use check::{
    CheckReport, Finding, Severity, Summary, check, check_repository, check_with_catalog,
    is_conventional,
};
pub use gitmonger_vcs::{ChangedEntry, GitBackend, Snapshot, TreeEntry};
pub use hunks::{HunkInfo, HunkPath, HunksReport, hunks};
pub use model::{
    Hunk, MessageStyle, Meta, ParseError, Plan, PlanFormat, Policy, Signer, Timestamps, Unit,
};
