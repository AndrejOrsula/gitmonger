#![forbid(unsafe_code)]
//! Public facade for gitmonger.

pub use gitmonger_core::order::Analysis;
pub use gitmonger_core::order::{OrderEdge, OrderError, OrderReport, order};
pub use gitmonger_core::process::interrupt;
pub use gitmonger_core::{
    AdminError, AdminSummary, BackupKind, BackupRef, BackupsReport, LockOwnerReport, UndoReport,
    UnlockReport, VerifiedCommit, VerifyError, VerifyOptions, VerifyReport, backups, undo, unlock,
    verify,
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
/// The same function as [`script`], under the name the command line uses.
///
/// Both names are supported public API; neither is deprecated.
pub use gitmonger_plan::jj::script as jj_script;
pub use gitmonger_plan::jj::{JjError, JjRevision, JjScript, resolve_change, script};
pub use gitmonger_plan::{Churn, ChurnError, ChurnPlan, churn};
pub use gitmonger_plan::{Dependency, DependencyPlan, dependency};
pub use gitmonger_plan::{Directory, DraftPlan, PlanContext, PlannerBackend, directory};
pub use gitmonger_plan::{
    ForgeCommand, ForgeError, ForgeOptions, ForgeProvider, ForgeReport, forge,
};
pub use gitmonger_plan::{HcError, HcPlan, import_hc};
pub use gitmonger_plan::{TodoError, TodoPlan, import_todo};
