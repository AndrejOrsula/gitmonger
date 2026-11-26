//! Public apply request, result and error types.

use std::path::PathBuf;

use gitmonger_vcs::write::BackendError;
use serde::Serialize;

use crate::{CheckReport, Finding, Summary};

/// Optional commit message trailer generated during replay.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ApplyTrailer {
    /// Record the resolved original target in a `Split-from` trailer.
    SplitFrom,
}

/// Options supplied by the caller, separate from the authored plan.
#[derive(Debug, Clone, Default)]
pub struct ApplyOptions {
    /// Explicit check command. Preview validates its arguments only.
    pub gate: Option<crate::GateOptions>,
    /// Persist the verified series. The default is a memory-only preview.
    pub write: bool,
    /// Acknowledge the documented shared-publication warning.
    pub published: bool,
    /// Require Git to classify every requested signature as good.
    pub require_good_signature: bool,
    /// Append a `Split-from` trailer with the resolved target.
    pub trailer: Option<ApplyTrailer>,
    /// Directory containing the plan, for relative schedule paths.
    /// If absent, relative schedule paths resolve from the repository path.
    pub plan_directory: Option<PathBuf>,
}

/// A commit built during replay or hashed during a preview.
#[derive(Debug, Clone, Serialize)]
pub struct AppliedCommit {
    /// One-based unit position.
    pub unit: usize,
    /// Commit object identity; unsigned during preview.
    pub oid: String,
    /// Tree identity.
    pub tree: String,
    /// Complete resulting commit message.
    pub message: String,
    /// Git's signature status, when signing was requested and executed.
    pub signature: Option<char>,
}

/// One source descendant recreated as a continuation of the split prefix.
#[derive(Debug, Clone, Serialize)]
pub struct AppliedDescendant {
    /// Original source descendant object id.
    pub source_oid: String,
    /// Recreated descendant object id.
    pub oid: String,
    /// Exact source tree identity retained by the rewritten commit.
    pub tree: String,
    /// Exact source commit message.
    pub message: String,
    /// Git's signature status, when signing was requested and executed.
    pub signature: Option<char>,
}

/// A verified series and its publication result.
#[derive(Debug, Serialize)]
pub struct ApplyReport {
    /// Check output and checkout restoration, when run during a write.
    pub gate: Option<crate::gate::session::GateReport>,
    /// Validation, publication, and signature findings.
    pub findings: Vec<Finding>,
    /// Plan coverage counts.
    pub summary: Summary,
    /// Whether the current branch was moved.
    pub applied: bool,
    /// Whether commit identities are unsigned preview identities.
    pub unsigned_preview: bool,
    /// Original target commit.
    pub source: String,
    /// Original branch head before replay.
    pub original_head: String,
    /// Original branch-head tree.
    pub original_tree: String,
    /// Resolved base commit.
    pub base: String,
    /// Last commit of the verified series.
    pub head: String,
    /// Verified final tree.
    pub tree: String,
    /// Last commit in the split prefix.
    pub split_head: String,
    /// Tree proven for the split prefix.
    pub split_tree: String,
    /// Ordered series.
    pub commits: Vec<AppliedCommit>,
    /// Recreated descendants, oldest first.
    pub descendants: Vec<AppliedDescendant>,
    /// Backup slot, when persistent replay succeeded.
    pub backup_ref: Option<String>,
    /// Run slot, when persistent replay succeeded.
    pub run_ref: Option<String>,
    /// Reference to the commit containing the saved plan.
    pub plan_ref: Option<String>,
    /// Reference to the reparent record containing the saved plan, when
    /// descendants were rewritten.
    pub reparent_ref: Option<String>,
}

/// Failure of validation, replay, verification or publication.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ApplyError {
    /// Check output and checkout restoration after failure.
    pub gate: Option<Box<crate::gate::session::GateReport>>,
    code: String,
    status: u8,
    pub(super) message: String,
    #[source]
    source: Option<Box<BackendError>>,
    /// Findings with path and unit details.
    pub findings: Vec<Finding>,
    /// A retained run reference, when a failed build produced commits.
    pub run_ref: Option<String>,
}

impl ApplyError {
    /// Stable finding code for the primary failure.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Process exit classification.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.status
    }

    pub(super) fn new(code: &str, status: u8, message: impl Into<String>) -> Self {
        Self {
            gate: None,
            code: code.into(),
            status,
            message: message.into(),
            source: None,
            findings: Vec::new(),
            run_ref: None,
        }
    }

    pub(super) fn backend(error: BackendError) -> Self {
        let status = if error.code() == "replay.path_conflict" {
            2
        } else {
            5
        };
        Self {
            gate: None,
            code: error.code().into(),
            status,
            message: error.to_string(),
            source: Some(Box::new(error)),
            findings: Vec::new(),
            run_ref: None,
        }
    }

    pub(super) fn invalid(report: CheckReport) -> Self {
        let code = report
            .findings
            .iter()
            .find(|finding| {
                matches!(
                    finding.code.as_str(),
                    "repo.range_multi_author"
                        | "plan.author"
                        | "repo.target_not_head"
                        | "repo.descendants"
                )
            })
            .map_or("plan.invalid", |finding| finding.code.as_str());
        Self {
            gate: None,
            code: code.into(),
            status: report.exit_code(),
            message: "plan failed validation".into(),
            source: None,
            findings: report.findings,
            run_ref: None,
        }
    }
}
