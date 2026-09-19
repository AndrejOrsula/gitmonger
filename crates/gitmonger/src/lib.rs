#![forbid(unsafe_code)]
//! Public facade for gitmonger.

pub use gitmonger_core::{
    AdminError, AdminSummary, BackupKind, BackupRef, BackupsReport, UndoReport, VerifiedCommit,
    VerifyError, VerifyOptions, VerifyReport, backups, undo, verify,
};
pub use gitmonger_core::{
    AppliedCommit, ApplyError, ApplyOptions, ApplyReport, ApplyTrailer, CheckReport, Finding,
    GitBackend, Hunk, MessageStyle, Meta, ParseError, Plan, PlanFormat, Policy, Severity, Signer,
    Snapshot, Summary, Timestamps, Unit, apply, check, model,
};
pub use gitmonger_core::{CacheMode, GateOptions, GateReport, GateRun, GateStage};
pub use gitmonger_core::{ExplainError, ExplainPath, ExplainReport, ExplainUnit, explain};
pub use gitmonger_core::{
    HunkInfo, HunkPath, HunksReport, check_repository, check_with_catalog, hunks,
};
pub use gitmonger_plan::{Directory, DraftPlan, PlanContext, PlannerBackend, directory};
