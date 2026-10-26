//! Public verification types and entry points.

use std::path::Path;

use serde::Serialize;
use thiserror::Error;

use gitmonger_vcs::{BackendError, Storage, VcsBackend, Writer};

use super::ordinary::ReparentReceipt;
use crate::check::{Finding, Severity, Summary};
use crate::limits::MAX_SPLIT_COMMITS;
use crate::{GateOptions, GateReport};

/// Options controlling foreign-history verification.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VerifyOptions {
    /// Require every commit to have Git status G.
    pub require_good_signature: bool,
    /// Permit unsigned commits, reporting them as warnings.
    pub allow_unsigned: bool,
    /// Execute the authored gate in the repository work-tree after auditing.
    pub gate: Option<GateOptions>,
}

/// One commit audited by verify.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedCommit {
    /// Resolved commit object id.
    pub oid: String,
    /// Git signature status.
    pub signature: char,
}

/// The complete read-only verification result.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VerifyReport {
    /// Gate execution and restoration evidence, when requested and run.
    pub gate: Option<GateReport>,
    /// Coverage, tree, signature, and provenance findings.
    pub findings: Vec<Finding>,
    /// Counts for the audited commit series and net source paths.
    pub summary: Summary,
    /// Resolved range base object id.
    pub base: String,
    /// Resolved range head object id.
    pub head: String,
    /// Resolved object id named by against.
    pub against: String,
    /// The range head tree object id.
    pub tree: String,
    /// Audited commits in chronological order.
    pub commits: Vec<VerifiedCommit>,
    /// Whether verification has no error findings.
    pub matches: bool,
}

impl VerifyReport {
    /// Return the public verification exit code.
    ///
    /// Repository errors take precedence over tree or signature errors, which
    /// in turn take precedence over coverage errors. Warnings are successful.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        let gate_exit = self.gate.as_ref().map(GateReport::exit_code);
        if gate_exit == Some(5)
            || super::support::has_error_code(&self.findings, "repo.")
            || super::support::has_error_code(&self.findings, "gate.base_failed")
            || super::support::has_error_code(&self.findings, "gate.target_failed")
        {
            5
        } else if super::support::has_error_code(&self.findings, "verify.") {
            4
        } else if gate_exit == Some(3) || super::support::has_error_code(&self.findings, "gate.") {
            3
        } else if self
            .findings
            .iter()
            .any(|finding| finding.severity == Severity::Error)
        {
            2
        } else {
            0
        }
    }
}

/// Errors that prevent the verification audit from being run.
#[derive(Debug, Error)]
pub enum VerifyError {
    /// The repository backend could not read the requested object or state.
    #[error("{0}")]
    Backend(#[source] BackendError),
    /// The range is not an exact, non-empty base..head expression.
    #[error("invalid verification range {range}: {message}")]
    InvalidRange {
        /// Original range expression.
        range: String,
        /// Validation detail.
        message: String,
    },
    /// The head does not reach the requested base through a linear chain.
    #[error("verification range {range} is not linear: {message}")]
    NonLinearRange {
        /// Original range expression.
        range: String,
        /// Traversal detail.
        message: String,
    },
    /// A tree object returned structurally invalid entries.
    #[error("invalid repository tree {tree}: {message}")]
    InvalidTree {
        /// Tree object id.
        tree: String,
        /// Structural or allocation detail.
        message: String,
    },
    /// The read-only diff could not represent or allocate its state.
    #[error("verification resources unavailable: {message}")]
    Resources {
        /// Resource failure detail.
        message: String,
    },
    /// The explicit gate argv is not directly executable.
    #[error("invalid gate argv: {message}")]
    Usage {
        /// Validation detail.
        message: String,
    },
}

impl VerifyError {
    /// Stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Backend(error) => error.code(),
            Self::InvalidRange { .. } => "repo.invalid_range",
            Self::NonLinearRange { .. } => "repo.non_linear_range",
            Self::InvalidTree { .. } => "repo.tree",
            Self::Resources { .. } => "repo.resources",
            Self::Usage { .. } => "usage",
        }
    }

    /// Human-readable error message.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Backend(error) => error.message(),
            Self::InvalidRange { message, .. }
            | Self::NonLinearRange { message, .. }
            | Self::InvalidTree { message, .. }
            | Self::Resources { message }
            | Self::Usage { message } => message,
        }
    }

    /// Public exit code for an operation that could not produce a report.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Usage { .. } => 1,
            Self::Backend(error) if error.code().starts_with("repo.") => 5,
            Self::InvalidRange { .. }
            | Self::NonLinearRange { .. }
            | Self::InvalidTree { .. }
            | Self::Resources { .. } => 5,
            Self::Backend(_) => 4,
        }
    }
}

/// Verify range against the independent target commit against.
///
/// The backend uses an in-memory writer storage mode unless an explicit gate is
/// requested. Gated verification uses persistent storage only for temporary
/// checkout and restores the original working-copy state before returning.
///
/// # Errors
///
/// Returns [`VerifyError`] when the repository or requested objects cannot be
/// read or the range cannot be resolved as a linear first-parent history. It
/// returns [`VerifyError::InvalidTree`] when tree structure is invalid, and
/// [`VerifyError::Resources`] when the bounded audit exceeds its limits or
/// cannot allocate required state. It also returns a usage error for invalid
/// gate arguments or conflicting signature-policy options.
pub fn verify(
    path: &Path,
    range: &str,
    against: &str,
    options: &VerifyOptions,
) -> Result<VerifyReport, VerifyError> {
    if let Some(gate) = options.gate.as_ref() {
        crate::gate::process::validate_argv(&gate.argv).map_err(|error| VerifyError::Usage {
            message: error.to_string(),
        })?;
    }
    let storage = if options.gate.is_some() {
        Storage::Persistent
    } else {
        Storage::Memory
    };
    let mut backend = Writer::open(path, storage).map_err(VerifyError::Backend)?;
    let mut audit_options = options.clone();
    audit_options.gate = None;
    let mut report = verify_with_backend(&backend, range, against, &audit_options)?;
    if let Some(gate) = options.gate.as_ref()
        && report.exit_code() == 0
    {
        super::gate::run_gate(&mut backend, &mut report, gate)?;
    }
    Ok(report)
}

/// Verify using an already opened read-only backend.
///
/// # Errors
///
/// Returns [`VerifyError`] when a requested object cannot be read or the range
/// is empty, non-ancestral, or contains a merge commit. It returns
/// [`VerifyError::InvalidTree`] when tree structure is invalid, and
/// [`VerifyError::Resources`] when the bounded audit exceeds its limits or
/// cannot allocate required state. It also returns a usage error when the
/// options request an unsupported gate or conflicting signature policies.
pub fn verify_with_backend<B: VcsBackend>(
    backend: &B,
    range: &str,
    against: &str,
    options: &VerifyOptions,
) -> Result<VerifyReport, VerifyError> {
    if options.allow_unsigned && options.require_good_signature {
        return Err(VerifyError::Usage {
            message: "--allow-unsigned conflicts with --require-good-signature".to_owned(),
        });
    }
    if options.gate.is_some() {
        return Err(VerifyError::Usage {
            message: "gated verification requires the repository-backed verify entry point"
                .to_owned(),
        });
    }
    let inputs = super::ordinary::load_inputs(backend, range, against)?;
    let receipt = super::reparent::discover_reparent_receipt(
        backend,
        &inputs.against_oid,
        &inputs.head_oid,
        &inputs.base.oid,
        inputs.retained_commit_bytes,
    )?;
    let has_reparent_plan = receipt
        .as_ref()
        .is_some_and(|receipt| receipt.plan.is_some());
    if !has_reparent_plan && inputs.records.len() > MAX_SPLIT_COMMITS {
        return Err(VerifyError::Resources {
            message: format!(
                "verification output contains {} split units; limit is {MAX_SPLIT_COMMITS}",
                inputs.records.len()
            ),
        });
    }
    if let Some(receipt) = receipt {
        let ReparentReceipt { plan, error } = receipt;
        if let Some(plan) = plan {
            return super::reparent::verify_reparent_with_backend(
                backend, inputs, &plan, error, options,
            );
        }
        return super::ordinary::verify_ordinary_with_backend(backend, inputs, error, options);
    }
    super::ordinary::verify_ordinary_with_backend(backend, inputs, None, options)
}
