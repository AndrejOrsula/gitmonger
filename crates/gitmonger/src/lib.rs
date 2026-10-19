#![forbid(unsafe_code)]
//! Public facade for gitmonger.
//!
//! This crate re-exports the plan model, checker, replay and verification
//! entry points of `gitmonger_core` and the planners of `gitmonger_plan`, so a
//! library user depends on one crate.
//!
//! # Read and convert a plan
//!
//! [`model::parse`] checks syntax and schema without opening a repository. The
//! typed [`Plan`] lists its ordered [`Unit`]s, and [`model::to_json`] renders
//! the machine-oriented form, which parses back to the same plan:
//!
//! ```
//! use gitmonger::{PlanFormat, Timestamps, model};
//!
//! let source = r#"
//! [meta]
//! target = "HEAD"
//!
//! [[unit]]
//! message = "refactor(parser): extract the token cursor"
//! hunks = [{ path = "src/parser.rs", lines = "10-24" }]
//!
//! [[unit]]
//! message = "feat(parser): accept trailing commas"
//! paths = ["src/parser.rs", "tests/parser.rs"]
//! "#;
//! let format = PlanFormat::from_path("split.toml").ok_or("unknown plan format")?;
//! let plan = model::parse(source, format)?;
//!
//! // Omitted fields take their documented defaults.
//! assert_eq!(plan.meta.base, "auto");
//! assert_eq!(plan.meta.timestamps, Timestamps::Preserve);
//!
//! let subjects: Vec<&str> = plan.units.iter().map(|unit| unit.message.as_str()).collect();
//! assert_eq!(
//!     subjects,
//!     [
//!         "refactor(parser): extract the token cursor",
//!         "feat(parser): accept trailing commas",
//!     ]
//! );
//! assert_eq!(plan.units[0].hunks[0].lines.as_deref(), Some("10-24"));
//! assert_eq!(plan.units[1].paths, ["src/parser.rs", "tests/parser.rs"]);
//!
//! let json = model::to_json(&plan)?;
//! assert_eq!(model::parse(&json, PlanFormat::Json)?, plan);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Check and preview against a repository
//!
//! [`check_repository`] resolves a plan against a repository without changing
//! it. [`apply()`] with the default [`ApplyOptions`] replays the series in
//! memory and verifies its final tree without moving the branch; setting
//! [`ApplyOptions::write`] publishes it. This example needs a Git repository,
//! so it is compiled but not run:
//!
//! ```no_run
//! use std::path::Path;
//!
//! use gitmonger::{ApplyOptions, PlanFormat, apply, check_repository, model};
//!
//! let repository = Path::new(".");
//! let plan = model::parse(&std::fs::read_to_string("../split.toml")?, PlanFormat::Toml)?;
//!
//! let report = check_repository(repository, &plan)?;
//! for finding in &report.findings {
//!     eprintln!("{:?} {}: {}", finding.severity, finding.code, finding.message);
//! }
//! if report.ok() {
//!     let preview = apply(repository, &plan, &ApplyOptions::default())?;
//!     assert!(!preview.applied);
//!     for commit in &preview.commits {
//!         println!("{} {}", commit.oid, commit.message);
//!     }
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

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

/// Input limits that frontends apply while reading importer files.
pub mod limits {
    pub use gitmonger_plan::limits::{MAX_HC_INPUT_BYTES, MAX_TODO_BYTES};
}
