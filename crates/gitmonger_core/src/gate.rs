//! Direct, serial gate execution and reachability evidence.

pub mod cache;
pub mod languages;
pub mod probe;
pub mod process;
pub mod rust;
pub mod session;

use serde::{Deserialize, Serialize};

use crate::{Finding, Severity};

/// Whether an explicitly requested gate may reuse repository-local evidence.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    /// Read and, during apply, update tree-keyed Git notes.
    #[default]
    Use,
    /// Execute every gate without reading or updating notes.
    Bypass,
}

/// Explicit gate request, resolved by the caller from flags or plan policy.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GateOptions {
    /// Executable followed by its literal arguments; never shell input.
    pub argv: Vec<String>,
    /// Continue after unit failures, while still refusing publication.
    pub keep_going: bool,
    /// Repository-local cache behavior.
    pub cache: CacheMode,
    /// Wall-clock limit for each gate invocation. A gate that is still running
    /// when it elapses has its process group killed and fails its stage with
    /// a `gate.timeout` warning. `None` waits for the gate to exit. The limit
    /// is not part of the gate identity, so it does not affect the cache.
    pub timeout: Option<std::time::Duration>,
}

/// Compute the versioned identity of an exact gate argument vector.
///
/// NUL separators preserve argument boundaries, including empty arguments.
/// The executable's name and every argument participate in the identity.
///
/// # Errors
///
/// Returns `usage` for an absent executable or an embedded NUL, or a repository
/// hash error if the digest cannot be produced.
pub fn argv_hash(argv: &[String]) -> Result<String, gitmonger_vcs::BackendError> {
    process::validate_argv(argv)
        .map_err(|error| gitmonger_vcs::BackendError::new(error.code(), error.to_string()))?;
    gitmonger_vcs::hash::sha256(
        // Bump the gate identity when reachability evidence semantics change;
        // old notes may contain dep-info attributed from a shared target dir.
        std::iter::once(b"gitmonger-gate-argv-v2\0".as_slice()).chain(
            argv.iter()
                .flat_map(|argument| [argument.as_bytes(), b"\0".as_slice()]),
        ),
    )
}

/// Position of a gate invocation in the baseline/series sequence.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GateStage {
    /// Original target's parent.
    Base,
    /// Original target commit.
    Target,
    /// One-based output unit.
    Unit {
        /// Position of the output commit in its plan or audited range.
        unit: usize,
    },
    /// One-based rewritten descendant after the split prefix.
    Descendant {
        /// Position of the rewritten descendant in the source suffix.
        descendant: usize,
    },
}

impl GateStage {
    /// Return the one-based plan-unit position; baselines and descendants have
    /// no plan-unit index.
    #[must_use]
    pub const fn unit(&self) -> Option<usize> {
        match self {
            Self::Unit { unit } => Some(*unit),
            Self::Base | Self::Target | Self::Descendant { .. } => None,
        }
    }

    /// Failure code for a nonzero raw subprocess status at this stage.
    #[must_use]
    pub const fn failure_code(&self) -> &'static str {
        match self {
            Self::Base => "gate.base_failed",
            Self::Target => "gate.target_failed",
            Self::Unit { .. } => "gate.failed",
            Self::Descendant { .. } => "gate.descendant_failed",
        }
    }
}

/// Classify gate findings according to the documented baseline precedence.
#[must_use]
pub fn exit_code(findings: &[Finding]) -> u8 {
    let mut status = 0;
    for finding in findings {
        if finding.severity != Severity::Error {
            continue;
        }
        if finding.code.starts_with("repo.")
            || matches!(
                finding.code.as_str(),
                "gate.base_failed" | "gate.target_failed"
            )
        {
            return 5;
        }
        status = 3;
    }
    status
}

#[cfg(test)]
mod tests {
    use super::{GateStage, argv_hash, exit_code};
    use crate::{Finding, Severity};

    #[test]
    fn baseline_failure_is_not_attributed_to_a_unit() {
        let stage = GateStage::Base;
        assert_eq!(stage.unit(), None);
        let finding = Finding {
            code: stage.failure_code().into(),
            severity: Severity::Error,
            path: None,
            unit: stage.unit(),
            message: "base command failed".into(),
        };
        assert_eq!(exit_code(&[finding]), 5);
    }

    #[test]
    fn unit_failures_are_gate_errors_and_unprobed_warnings_are_successful() {
        let mut finding = Finding {
            code: "gate.unprobed".into(),
            severity: Severity::Warn,
            path: Some("source.unknown".into()),
            unit: Some(2),
            message: "no probe".into(),
        };
        assert_eq!(exit_code(&[finding.clone()]), 0);
        finding.code = GateStage::Unit { unit: 2 }.failure_code().into();
        finding.severity = Severity::Error;
        assert_eq!(exit_code(&[finding]), 3);
    }

    #[test]
    fn cache_identity_preserves_argument_boundaries_and_empty_arguments() {
        let joined = argv_hash(&["gate".into(), "a b".into()]).expect("argv");
        let split = argv_hash(&["gate".into(), "a".into(), "b".into()]).expect("argv");
        let empty = argv_hash(&["gate".into(), String::new()]).expect("argv");
        let absent = argv_hash(&["gate".into()]).expect("argv");
        assert_ne!(joined, split);
        assert_ne!(empty, absent);
        assert!(argv_hash(&[]).is_err());
        assert!(argv_hash(&["gate".into(), "a\0b".into()]).is_err());
    }
}
